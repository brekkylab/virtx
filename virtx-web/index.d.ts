// A virtx client in a browser, over `virtx-core` built for `wasm32`: virtx-node's declarations,
// copied, without what needs a host of its own. Field names are the wire's, camelCased.

/** A request failed: the server's error, the transport's, or the library's. */
export class VirtxError extends Error {
  /**
   * Where it failed: the server answered with an error, the job it started failed, the
   * connection failed, or this side did. Tell errors apart by it and `status`, not the message.
   */
  source: 'server' | 'job' | 'transport' | 'client'
  /**
   * The HTTP status the server refused the request with, if it did: `404` for what does not
   * exist, `409` for what is in use or has ended, and the like.
   */
  status: number | null
  /**
   * The protocol's code the server refused the request with, where it answered one:
   * `not_found`, `in_use` and the like -- what to branch on, not the message.
   */
  code: string | null
  /** The server's response body, where it was not a JSON error. */
  body: string | null
  /**
   * How many bytes of a write to a job's stdin went in before its process closed the stdin under
   * it: that `409`, `ended`, alone has it.
   */
  written: number | null

  /** Make the error `index.js` raises; every argument but `message` defaults as there. */
  constructor(
    message: string,
    status?: number | null,
    body?: string | null,
    source?: 'server' | 'job' | 'transport' | 'client',
    code?: string | null,
    written?: number | null,
  )
}

/**
 * Load the module, from `module` (its URL, or its bytes) or from beside `pkg/virtx_web.js`:
 * awaited once, before the first client. Loading it again does nothing.
 */
export function init(
  module?: string | URL | Request | Response | BufferSource | WebAssembly.Module,
): Promise<unknown>

/** An image by a tag on it, as `name:tag`. */
export interface ImageTag {
  type: 'tag'
  tag: string
}

/** An image by the digest of its manifest, as `algorithm:hex`. */
export interface ImageDigest {
  type: 'digest'
  digest: string
}

/** An image, by a tag on it or by its digest. */
export type ImageName = ImageTag | ImageDigest

/** A full `sha256:` or `sha512:` digest is a digest, any other string a tag. */
export function imageName(image: string | ImageName): ImageName

export type Step =
  | { run: string }
  | { env: { key: string; value: string } }
  | { workdir: string }
  | { copy: { from: string; to: string } }

/** A base and the steps over it. Each step returns the recipe, so they chain. */
export class Recipe {
  constructor(base: string, steps?: Step[])
  base: string
  steps: Step[]
  /** A command, run through `sh -c` with every earlier `env`. */
  run(command: string): this
  /** A variable for every later `run` and the built image's config. */
  env(key: string, value: string): this
  /** Where later steps run, and the built image's working directory. */
  workdir(directory: string): this
  /** The file or directory at `source`, an absolute path on the server's machine, at `destination` in the image: built only by a server on this machine, as `Client.spawn` starts one. */
  copy(source: string, destination: string): this
  toJSON(): { v: 1; base: string; steps: Step[] }
}

/** A notification about a request: how far it has got, what that will reach when known, and its `content`, if it sent one, such as a line of its log. */
export interface Progress<C> {
  progress: number
  total?: number
  content?: C
}

/** Each of a request's notifications, then what it answered. */
export type Event<T, C> = { progress: Progress<C> } | { output: T }

export type ImageJobKind = 'pull' | 'push' | 'build'

/** What the server answers about a build, pull or push it runs. */
export interface ImageJobInfo {
  id: string
  kind: ImageJobKind
  /** The tag it points, or the image it pushes. */
  reference: string
  running: boolean
  /** The digest of the manifest, as `algorithm:hex`, once it has succeeded. */
  digest?: string
  /** Why it failed, once it has. */
  error?: string
}

/**
 * A build, pull or push the server runs, as starting it or asking for it answered, and the
 * client that reaches it: what reads its log. Dropping it leaves the job; `remove` removes it.
 */
export class ImageJob implements ImageJobInfo {
  private constructor()
  /** The client its requests go through. */
  readonly client: Client
  id: string
  kind: ImageJobKind
  reference: string
  running: boolean
  digest?: string
  error?: string
  /** It as the server has it now. */
  get(): Promise<ImageJob>
  /**
   * Its log, from its start or after the entry numbered `after`, ending after its `end` entry,
   * or throwing the `VirtxError` it failed with in that entry's place.
   */
  log(after?: number): AsyncGenerator<ImageJobEntry>
  /** Follow it to its end, each line of its log printed if `print`: the digest it ended with. Rejects with why it failed. */
  complete(options?: CompleteOptions): Promise<string>
  /** Cancel it if it runs, and forget it. */
  remove(): Promise<void>
}

/** How an image job that succeeded ended. One that failed throws its error in this entry's place. */
export type ImageJobEnd = { digest: string }

/** An entry of an image job's log, numbered by `id`; `end` is the last. */
export type ImageJobEntry = { id: number } & (
  | { log: string }
  | { truncated: Record<string, never> }
  | { end: ImageJobEnd }
)

/** Credentials for a remote image registry. A `basic` password may be an access token the registry takes in its place. */
export type RegistryAuth =
  | { type: 'basic'; username: string; password: string }
  | { type: 'bearer'; token: string }

/** The credentials a server wants with every request: a token, sent as `Authorization: Bearer <token>`. */
export type Auth =
  | { type: 'bearer'; token: string }
  | { type: 'command'; program: string; args?: string[] }

export interface ImageListOutputItem {
  /** The tag, as `name:tag`. */
  reference: string
  /** The digest of the manifest it points at, as `algorithm:hex`. */
  digest: string
}

export interface ImagePruneOutput {
  /** The digest of each image deleted, as `algorithm:hex`. */
  images: string[]
  /** How many bytes the server freed. */
  reclaimed: number
}

/** A user's role in a project: an owner manages its members and removes it; a member uses what is in it. */
export type Role = 'owner' | 'member'

/** What the server answers about a project. */
export interface ProjectInfo {
  /** What names it on any server, given it once. */
  id: string
  /** What its owner names it, among their projects. */
  name: string
  /** The user whose project it is: absent for one of no user's, such as one made over stdio. */
  owner?: string
  /** The client's role in it. */
  role: Role
}

/** What the server answers about a member of a project. */
export interface ProjectMemberInfo {
  /** The user, as the server names them, such as an email address. */
  user: string
  role: Role
}

/**
 * A project the client has a role in, as making it or asking for it answered, and the client
 * that reaches it: its members, and its removal. What is in it, a client reaches with the
 * project set (`setProject`). Dropping it leaves the project; `remove` removes it.
 */
export class Project implements ProjectInfo {
  private constructor()
  /** The client its requests go through. */
  readonly client: Client
  id: string
  name: string
  owner?: string
  role: Role
  /** Its members, with their roles. */
  members(): Promise<ProjectMemberInfo[]>
  /** Give `user` `role` in it, adding them if they are no member. */
  setMember(user: string, role: Role): Promise<ProjectMemberInfo>
  /** Take `user`'s role in it away: theirs to do, leaving it, or an owner's. */
  removeMember(user: string): Promise<void>
  /** Delete it and everything in it. */
  remove(): Promise<void>
}

/** What the server answers about a volume. */
export interface VolumeInfo {
  name: string
  /** The bytes the volume's files took on the server when it was answered. */
  size: number
}

/** A remote source's type, without its credentials. */
export type SourceType = 'notion' | 'gdrive' | 'onedrive'

/** The pages a Notion integration can reach. */
export interface NotionSource {
  type: 'notion'
  apiKey: string
}

/** A Google Drive. */
export interface GdriveSource {
  type: 'gdrive'
  clientId: string
  clientSecret: string
  refreshToken: string
}

/** A OneDrive. `clientSecret` is for a confidential app; a public one, as a personal account's usually is, has none. */
export interface OnedriveSource {
  type: 'onedrive'
  clientId: string
  clientSecret?: string
  refreshToken: string
}

/** What a source in a volume reaches, and the credentials to reach it. */
export type RemoteSource = NotionSource | GdriveSource | OnedriveSource

/** One remote source in a volume. Its credentials are not answered. */
export interface VolumeSource {
  /** Where it is in the volume. */
  path: string
  sourceType: SourceType
}

/** What a file or directory is. */
export interface Metadata {
  isDir: boolean
  /** Its size in bytes; `0` for a directory. */
  size: number
  /** When it was last modified, in seconds since the Unix epoch, if the server says. */
  modified?: number
  /** Its entity tag as an `ETag` header spells it, if the server gives one: what `writeFile` takes as `ifMatch`. */
  etag?: string
}

/** One entry of a directory. */
export interface DirEntry {
  /** Its name in the directory: one path segment. */
  name: string
  metadata: Metadata
}

/**
 * The files of a `Volume` or a `Sandbox`. A path is relative to its root, as
 * `dir/file.txt`; the empty path is the root, and the server refuses one that leads outside.
 */
export class Files {
  protected constructor()
  /** The client its requests go through. */
  readonly client: Client
  statFile(path: string): Promise<Metadata>
  exists(path: string): Promise<boolean>
  isFile(path: string): Promise<boolean>
  isDir(path: string): Promise<boolean>
  readDir(path: string): Promise<DirEntry[]>
  /** From `offset`, `length` bytes of the file or all that is left. */
  readFile(path: string, offset?: number, length?: number): Promise<Uint8Array>
  /** The whole file as text, which it has to be: UTF-8. */
  readText(path: string): Promise<string>
  /**
   * The whole file, created if it does not exist; its parent directory must exist. With `ifMatch`, the `etag`
   * a stat gave, the write goes only while the file still has it, and is refused with a `412` otherwise.
   */
  writeFile(path: string, content: Uint8Array | string, ifMatch?: string): Promise<void>
  /** The parent must exist. */
  createDir(path: string): Promise<void>
  /** As `mkdir -p`: parents created as needed, one there already left as it is; `405` when a file is there. */
  createDirAll(path: string): Promise<void>
  /** A directory goes with everything in it. With `missingOk`, nothing being there is fine, as `rm -f`. */
  removeFile(path: string, missingOk?: boolean): Promise<void>
  /** What is at `to` is replaced if `overwrite`, and the move refused if not and something is there. */
  renameFile(from: string, to: string, overwrite?: boolean): Promise<void>
  /** A directory with everything in it; `overwrite` as in `renameFile`. */
  copyFile(from: string, to: string, overwrite?: boolean): Promise<void>
}

/**
 * A volume the server holds, as making it or asking for it answered, and the client that reaches
 * it: its files and the sources in it. Dropping it leaves the volume; `remove` removes it.
 */
export class Volume extends Files implements VolumeInfo {
  private constructor()
  name: string
  size: number
  /** The sources in it, without their credentials. */
  sources(): Promise<VolumeSource[]>
  /** Add `source` at `path` in it, a directory the source creates. */
  addSource(path: string, source: RemoteSource): Promise<VolumeSource>
  /** Take away the source at `path`, leaving what it reaches as it is. */
  removeSource(path: string): Promise<void>
  /** Delete it and everything in it. */
  remove(): Promise<void>
}

/**
 * Where a sandbox's VM is: `up`, it runs; `parked`, stopped while nothing used the sandbox, and
 * booted again by its next command or request to its files; `exited`, it ended on its own, or
 * with the sandbox, and nothing boots it again.
 */
export type SandboxState = 'up' | 'parked' | 'exited'

/** What the server answers about a sandbox. */
export interface SandboxInfo {
  id: string
  /** The name it was made with, which `findSandbox` finds it by. */
  name?: string
  /** The digest of the image it was made from. */
  image: string
  /** The tag it was made by, spelled as it was asked for, as the tag was then; absent for one made by digest. */
  tag?: string
  /** Where its VM is. */
  state: SandboxState
  /** Whether it takes processes: `false` once its VM has exited, as `state` `exited` says. */
  running: boolean
  /** How many vCPUs its VM boots with, from its next boot on; absent from an older server. */
  vcpus?: number
  /** Memory its VM boots with, in MiB, from its next boot on; absent from an older server. */
  memoryMib?: number
  /** How much it may write over its image, in GiB, as large as its VM next boots with; absent from an older server. */
  diskGib?: number
  /** When the server made it: an RFC 3339 time in UTC, as `Date.parse` reads one; absent from an older server. */
  createdAt?: string
  /** Its ports, on either side, if it was given some. */
  ports?: SandboxPort[]
  /** virtx's own programs it has at `/abin`, if it was made with some. */
  abins?: string[]
  /** The named volumes mounted into it, not its anonymous ones, if it was made with some; absent from an older server. */
  volumes?: SandboxVolume[]
  /** Why it takes nothing but `remove`, for one its server could not know again after a restart. */
  error?: string
}

/**
 * A sandbox the server holds, as making it or asking for it answered, and the client that reaches
 * it, to run processes in it and read and write its files, its root as its processes see it, as
 * `etc/hostname`. Dropping it leaves the sandbox; `remove` removes it.
 */
export class Sandbox extends Files implements SandboxInfo {
  private constructor()
  id: string
  name?: string
  image: string
  tag?: string
  state: SandboxState
  running: boolean
  vcpus?: number
  memoryMib?: number
  diskGib?: number
  createdAt?: string
  ports?: SandboxPort[]
  abins?: string[]
  volumes?: SandboxVolume[]
  error?: string
  /** Start `cmd` in it: the job, and its output as the job's `log`. */
  exec(cmd: string[], options?: SandboxExecOptions): StartedJob<SandboxJob, SandboxJobEntry>
  /** Every job in it. */
  jobs(): Promise<SandboxJob[]>
  /** The job `id` in it. */
  job(id: string): Promise<SandboxJob>
  /**
   * Resize it: its vCPUs and memory from its VM's next boot on, and its disk grown, never shrunk,
   * as its VM next boots. A VM up and unused is stopped for its vCPUs or memory to change, and
   * one in use is refused `409`; its disk alone stops nothing. What is left out stays as it is.
   * Answers it as it is to be, with its `state` now: one `up` is the size it booted with until it
   * boots again.
   */
  resize(options?: SandboxResizeOptions): Promise<Sandbox>
  /** Stop it, end its jobs and forget it, with everything it wrote outside its named volumes. */
  remove(): Promise<void>
}

/** What `Sandbox.resize` changes; whatever is left out stays as it is. */
export interface SandboxResizeOptions {
  vcpus?: number
  memoryMib?: number
  /** How much it may write over its image, in GiB, at most 1024: grown, never shrunk. */
  diskGib?: number
}

/** Which side of a sandbox a port is on: in the sandbox, where connections to it come from local, or on local, the machine a client forwards it from, where the sandbox's processes reach it at `10.0.2.2`. */
export type PortSide = 'sandbox' | 'local'

/** A sandbox's port, on either side, as it was made with it. */
export interface SandboxPort {
  port: number
  /** Which side it is on. */
  on: PortSide
  /** For a port in the sandbox, the loopback address a server on this machine has it reached at: absent from a server reachable from other machines, and for a port on local. */
  url?: string
  /** What it is for, as it was asked for with. */
  label?: string
}

/** A sandbox's port to make it with: a number for a port in the sandbox that says nothing more, or one that says its side, `'sandbox'` unless it says otherwise, and what it is for, up to 128 characters. */
export type PortSpec = number | { port: number; on?: PortSide; label?: string }

/** A named volume mounted into a sandbox, as it was made with it. */
export interface SandboxVolume {
  /** Which volume, by name, as `getVolume` takes it. */
  volume: string
  /** Where it appears to processes. */
  path: string
  readonly: boolean
}

/** What an egress rule matches: one host by name, a domain and every name under it, an IP address, or every address in a CIDR block, such as `203.0.113.0/24`. */
export type EgressTarget = { host: string } | { domain: string } | { ip: string } | { cidr: string }

/** One rule of an `EgressPolicy`: whether flows to its target are allowed or denied. */
export interface EgressRule {
  effect: 'allow' | 'deny'
  target: EgressTarget
}

/** Which flows to the internet a sandbox's processes may open, held at its VM's gateway. With one, its network is default-deny: a flow goes only where an allow rule matches and no deny rule does, and an empty policy denies everything. A name resolves only where an allowed `host` or `domain` covers it, and an address it resolved to is reached; a bare address only where an allowed `ip` or `cidr` covers it. */
export interface EgressPolicy {
  rules: EgressRule[]
}

/** Whatever is left out the server picks. */
/** Where a volume is mounted into a sandbox, and which: a `Volume` or its name. One without `volume` is an anonymous volume: a directory of the sandbox's own disk, outside the overlay that is its root, which starts empty and goes with it. */
export interface VolumeMount {
  /** Where it appears to processes: absolute. */
  path: string
  volume?: string | Volume
  /** Mounted read-only, so a process's write in it fails. Refused of an anonymous volume. */
  readonly?: boolean
}

export interface SandboxCreateOptions {
  /** A name to find it again by, with `findSandbox`, rather than keeping its id: letters, digits, `.`, `_` and `-`, not starting with `.` or `-`, at most 128, or it is refused with `400`; one another sandbox has is refused with `409`. */
  name?: string
  network?: boolean
  /** Its TCP ports: one in it is opened in it, reserved as it is made, and one on local is reached by its processes at `10.0.2.2`, with or without a `network`: `[8080, { port: 5037, on: 'local', label: 'adb' }]`. */
  ports?: PortSpec[]
  vcpus?: number
  memoryMib?: number
  /** How much it may write over its image, in GiB, at most 1024, which goes with it. */
  diskGib?: number
  gpu?: boolean
  gpuMemoryMib?: number
  /** Where each volume is mounted, in order. */
  volumes?: VolumeMount[]
  /** virtx's own programs it gets at `/abin`, by name, each with its `SKILL.md` at `/abin/skills/{name}/`. */
  abins?: string[]
  /** Its flows to the internet held to a policy at its VM's gateway: `{ rules: [{ effect: 'allow', target: { domain: 'pypi.org' } }] }`. Refused with `400` beside `network: false`. */
  egressPolicy?: EgressPolicy
}

/** A way in to make a sandbox of a package, and reach it after, for one who is no member of its project: whoever sends a JSON Web Token `issuer` signed for `audience` carrying each of `claims`, their subject its `sub` of that issuer, its keys at `jwks` where given and otherwise where the issuer's discovery document says. Each request they send carries such a token. */
export type PackageAccess = {
  type: 'jwt'
  issuer: string
  audience: string
  jwks?: string
  claims?: Record<string, unknown>
}

/** A way in of a type this client does not know, by its type alone: one a newer server answers. */
export interface OtherAccess {
  type: string
}

/** How many sandboxes made of a package by those its access lets in may live at once: all of theirs, and each subject's. */
export interface PackageLimits {
  sandboxes?: number
  perSubject?: number
}

/** What a package is beside the sandbox it makes. */
export interface PackageOptions extends Omit<SandboxCreateOptions, 'name'> {
  /** How large one its access let in may resize a sandbox they made of it. */
  max?: SandboxResizeOptions
  /** Who beside the project's members may make one. With any, its named volumes are mounted read-only. */
  access?: PackageAccess[]
  /** The web pages they may do so from, and reach it from, as `https://app.example`. */
  origins?: string[]
  limits?: PackageLimits
}

/** What the server answers about a package. */
export interface PackageInfo {
  /** The id the server gave it, which names its project with it: what an app names it by. */
  id: string
  name: string
  /** What each sandbox made of it is made with, its keys camelCased as `SandboxCreateOptions` has them. */
  sandbox: Record<string, unknown>
  max?: SandboxResizeOptions
  access: (PackageAccess | OtherAccess)[]
  origins: string[]
  limits?: PackageLimits
}

/** A package the server keeps, and the client that reaches it: what makes sandboxes of it. Dropping it leaves the package; `remove` removes it. */
export class Package implements PackageInfo {
  private constructor()
  /** The client its requests go through. */
  readonly client: Client
  id: string
  name: string
  sandbox: Record<string, unknown>
  max?: SandboxResizeOptions
  access: (PackageAccess | OtherAccess)[]
  origins: string[]
  limits?: PackageLimits
  /** A sandbox made of it, named `name` where one is given. */
  createSandbox(options?: PackageSandboxOptions): Promise<Sandbox>
  /** The sandboxes made of it that the client's credentials made. */
  listSandbox(): Promise<Sandbox[]>
  /** Remove it. The sandboxes made of it stay, each reached by who made it. */
  remove(): Promise<void>
}

/** What making a sandbox of a package takes beside it. */
export interface PackageSandboxOptions {
  /** A name to find it again by, which a member alone may give. */
  name?: string
  /** Its ports on local, each `on: 'local'`, beside those the package gives it in the sandbox. */
  ports?: PortSpec[]
}

/**
 * One sandbox, made of a package for whom its access lets in, and reached as they are: what an
 * app's user runs processes in, reads and writes the files of, and forwards the ports of, as
 * `sandbox`. Every request carries the token it was made with, which reaches the sandboxes that
 * user made of the package and nothing else.
 *
 * The sandbox lives until it is deleted, with `remove`: closed, or left by `await using`, this
 * leaves it, to be come back to with `open` by its id.
 */
export class AppClient {
  private constructor()
  /**
   * Make a sandbox of the package named `pkg` in the project `project`, by the project's id, on
   * the server at `url`, as `auth` lets in -- a bearer token of the issuer its access names, sent
   * with every request from then on -- with `ports` on local beside those the package gives it in
   * the sandbox. Refused as the server refuses making it: `401` or `403` for one the package does
   * not let in, and `429` past its limits.
   */
  static create(
    url: string,
    project: string,
    pkg: string,
    auth: Auth | null,
    options?: { ports?: PortSpec[] },
  ): Promise<AppClient>
  /**
   * Reach again the sandbox `sandbox` in the project `project`, each by its id, one made of a
   * package as `auth` lets in, such as `Client.listPackageSandbox` finds: refused `401` or `403`
   * for one they did not make, or one deleted.
   */
  static open(url: string, project: string, auth: Auth, sandbox: string): Promise<AppClient>
  readonly sandbox: Sandbox
  /** Close the client, leaving its sandbox as it is. */
  close(): Promise<void>
  /** Delete its sandbox, and close the client. */
  remove(): Promise<void>
  [Symbol.asyncDispose](): Promise<void>
}

export interface SandboxExecOptions {
  /** Keep its stdin open for the job's `writeStdin`. */
  stdin?: boolean
  /** Kill it after this long. */
  timeoutMs?: number
  /**
   * Variables set for it on top of the sandbox's environment, each name to its value, the names
   * sent as they are. A name that is empty or holds `=` or NUL, and a value that holds NUL, are
   * refused.
   */
  env?: Record<string, string>
  /** Its working directory, made first where it is not there. The sandbox's default without it; an empty one, or one that holds NUL, is refused. */
  cwd?: string
}

/**
 * Why a process did not end by itself: the server, or the kernel, killed it, as `SIGKILL` does,
 * its code `137`. `timeout`, its `timeoutMs` ran out; `cancelled`, its job was removed while it
 * ran, its sandbox still there; `sandbox_deleted`, its sandbox was removed under it; `vm_exited`,
 * its sandbox's VM exited on its own under it; `oom`, its memory ran out; `restarted`, its server
 * restarted while it ran, keeping its sandbox. Any other string is a reason this version does not
 * know, as the server said it.
 */
export type SandboxJobEndReason =
  | 'timeout'
  | 'cancelled'
  | 'sandbox_deleted'
  | 'vm_exited'
  | 'oom'
  | 'restarted'
  | (string & {})

/** What the server answers about a process started in a sandbox. */
export interface SandboxJobInfo {
  id: string
  kind: 'exec'
  pid: number
  cmd: string[]
  running: boolean
  /** When its process started: an RFC 3339 time in UTC, as `Date.parse` reads one. */
  startedAt: string
  /** When it ended, once it has: an RFC 3339 time in UTC. */
  endedAt?: string
  /** Its exit code, once it has ended. */
  code?: number
  /** Why it ended, once it has, if it did not end by itself. */
  reason?: SandboxJobEndReason
}

/**
 * A process started in a sandbox, as starting it or asking for it answered, and the client and
 * sandbox that reach it: what signals it, writes to its stdin and reads its log. Dropping it
 * leaves the job; `remove` removes it.
 */
export class SandboxJob implements SandboxJobInfo {
  private constructor()
  /** The client its requests go through. */
  readonly client: Client
  /** The id of the sandbox it runs in. */
  readonly sandboxId: string
  id: string
  kind: 'exec'
  pid: number
  cmd: string[]
  running: boolean
  startedAt: string
  endedAt?: string
  code?: number
  reason?: SandboxJobEndReason
  /** It as the server has it now. */
  get(): Promise<SandboxJob>
  /** Send `signal`, a name such as `'SIGTERM'`, to its process and every one it started. */
  signal(signal: string): Promise<void>
  /** Write `data` to its stdin, then close it if `eof`; resolves once it is written. */
  writeStdin(data?: string, eof?: boolean): Promise<void>
  /** Its log, from its start or after the entry numbered `after`, ending after its `end` entry. */
  log(after?: number): AsyncGenerator<SandboxJobEntry>
  /**
   * Follow it to its end, what its process writes to stdout and stderr printed there if
   * `print`: its exit code, `128 + signal` for one a signal ended.
   */
  complete(options?: CompleteOptions): Promise<number>
  /** Cancel it if it runs, killing its process, and forget it. */
  remove(): Promise<void>
}

/** An entry of a sandbox job's log, numbered by `id`; `end` is the last. */
export type SandboxJobEntry = { id: number } & (
  | { stdout: string }
  | { stderr: string }
  | { truncated: Record<string, never> }
  | { end: SandboxJobEnd }
)

/** How a process ended, last in its log: its exit code, and why, if it did not end by itself. */
export interface SandboxJobEnd {
  code: number
  reason?: SandboxJobEndReason
}

/** How a job's `complete` follows it. */
export interface CompleteOptions {
  /** Print its log as it is read, to stdout, and a process's stderr to stderr. */
  print?: boolean
}

/**
 * A job as it starts: a promise of the job `J`, an async iterable of its log's entries `E`,
 * read until its `end` entry, and `complete`, the job's own once started. The job starts at the
 * call, as a promise's work does, and once however the value is used: awaited, iterated,
 * completed, or each. Each loop reads the log from its start; leaving one leaves the job
 * running, which the job's `remove` cancels. A sandbox's `exec` iterated before the code awaits
 * anything else -- `for await (const entry of sandbox.exec(cmd))` -- starts the job and reads its
 * log as one request, where the server answers so; once anything is awaited between the call and
 * the loop, the job has started on its own and its log is a second request.
 */
export class StartedJob<J, E> extends Promise<J> implements AsyncIterable<E> {
  /** Start the job and follow it to its end, as its `complete` does. */
  complete<T>(
    this: StartedJob<{ complete(options?: CompleteOptions): Promise<T> }, E>,
    options?: CompleteOptions,
  ): Promise<T>
  [Symbol.asyncIterator](): AsyncGenerator<E>
}

/**
 * A client of one server over HTTP, made by the module `init` loads. Holds of one client are
 * counted: `clone` takes another, `close` lets this one go, and the client ends with the last.
 */
export class Client {
  /**
   * Reach the server at `url`, its base `http` or `https` URL, sending `auth`, the credentials
   * it wants, and `project`, the project every request is in (the user's own without one), with
   * every request. Refused when a token would go in the clear: over `http` to any host but this
   * machine.
   */
  static connect(url: string, auth?: Auth | null, project?: string | null): Client
  /**
   * Send `auth` with every request from now on, in place of what was given at `connect`: a new
   * token, when the server's are short-lived. Refused as at `connect`, the auth unchanged.
   */
  setAuth(auth: Auth | null): void
  /**
   * Name `project` in every request from now on. With null, none is
   * named, for the user's own project. A name no header carries throws, the project unchanged.
   */
  setProject(project: string | null): void
  /** Another hold of the same client. */
  clone(): Client
  /** Let go of this hold; the last ends the client, which the promise waits for. */
  close(): Promise<void>
  [Symbol.asyncDispose](): Promise<void>

  /** Start building `recipe`, to point `reference` (`name:tag`) at it. Its log is the job's `log`. */
  buildImage(
    recipe: Recipe | ReturnType<Recipe['toJSON']>,
    reference: string,
  ): StartedJob<ImageJob, ImageJobEntry>
  /** Start pulling `reference` from its registry, to point it at what it pulls; without `auth` the server pulls anonymously. */
  pullImage(reference: string, auth?: RegistryAuth): StartedJob<ImageJob, ImageJobEntry>
  /** Start pushing the image `reference` points at to the registry `reference` names; without `auth` the server pushes anonymously. */
  pushImage(reference: string, auth?: RegistryAuth): StartedJob<ImageJob, ImageJobEntry>
  /** Every image job the server holds. */
  listImageJob(): Promise<ImageJob[]>
  /** The image job `id`. */
  getImageJob(id: string): Promise<ImageJob>
  /** Every tag on the server's images, as `name:tag`, with the digest it points at. */
  listImage(): Promise<ImageListOutputItem[]>
  /** Point the tag `target` (`name:tag`) at the image `source` names (`name:tag` or `name@algorithm:hex`), moving it if it is in use. */
  tagImage(source: string, target: string): Promise<void>
  /** Remove the tag `reference` (`name:tag`), leaving the image it points at. The last tag of an image a sandbox or a build uses is refused `409`, and kept. */
  untagImage(reference: string): Promise<void>
  /** Remove the image `reference` names (`name:tag` or `name@algorithm:hex`), and every tag on it in that name. An image a sandbox or a build uses is refused `409`, with nothing removed. */
  removeImage(reference: string): Promise<void>
  /** Delete each image no tag points at and no sandbox uses, and what only such images held. */
  pruneImage(): Promise<ImagePruneOutput>
  /** Every project the client has a role in. */
  listProject(): Promise<Project[]>
  /** Make the project `name`, the client its owner. */
  createProject(name: string): Promise<Project>
  /** The project `name` names -- a project of the user's by name, or any by its id -- with the client's role in it. */
  getProject(name: string): Promise<Project>
  listVolume(): Promise<Volume[]>
  /** The server picks a name if none is given. */
  createVolume(name?: string): Promise<Volume>
  getVolume(name: string): Promise<Volume>
  /** Every package in the project. */
  listPackage(): Promise<Package[]>
  /** Keep the package `name`, made or replaced in whole: each sandbox made of it made of `image` as `createSandbox` makes one. Its image and named volumes have to be on the server already. */
  putPackage(name: string, image: string | ImageName, options?: PackageOptions): Promise<Package>
  /** The package `package` names: by its id, or its name in the project. */
  getPackage(pkg: string): Promise<Package>
  /** Make a sandbox of the package `pkg` names, by its id or its name, named `name` where one is given. */
  createPackageSandbox(pkg: string, options?: PackageSandboxOptions): Promise<Sandbox>
  /** The sandboxes made of the package `pkg` names that this client's credentials made: a member's, every one; one its access let in, those of the same issuer and subject. A server over stdio answers none of this. */
  listPackageSandbox(pkg: string): Promise<Sandbox[]>
  /** Every sandbox the server holds. */
  listSandbox(): Promise<Sandbox[]>
  /** `image` has to be on the server already, pulled or built: this does not pull it, and a tag the server has no image by is refused with `404`. */
  createSandbox(image: string | ImageName, options?: SandboxCreateOptions): Promise<Sandbox>
  /** The sandbox `id`. */
  getSandbox(id: string): Promise<Sandbox>
  /** The sandbox named `name`, or `undefined` if none is. */
  findSandbox(name: string): Promise<Sandbox | undefined>
}
