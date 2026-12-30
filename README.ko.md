<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/brekkylab/virtx/main/assets/virtx-logo-signature-white.svg">
    <img alt="virtx" src="https://raw.githubusercontent.com/brekkylab/virtx/main/assets/virtx-logo-signature-black.svg" width="352" style="max-width: 50%;">
  </picture>
</p>

<h3 align="center">AI 에이전트를 위한 microVM 샌드박스</h3>

<p align="center">Docker도, 따로 띄울 데몬도 필요 없습니다.</p>

<p align="center">
  <img src="https://cdn.simpleicons.org/python" width="16"/> <a href="https://pypi.org/project/virtx/"><img src="https://img.shields.io/pypi/v/virtx?color=blue&label=virtx" alt="PyPI"></a>
  <img src="https://cdn.simpleicons.org/nodedotjs" width="16"/> <a href="https://www.npmjs.com/package/@brekkylab/virtx"><img src="https://img.shields.io/npm/v/@brekkylab/virtx?label=@brekkylab/virtx&color=339933" alt="npm node"></a>
  <img src="https://cdn.simpleicons.org/rust/000000/ffffff" width="16"/> <a href="https://crates.io/crates/virtx"><img src="https://img.shields.io/crates/v/virtx?label=virtx&color=dea584" alt="crates.io"></a>
</p>

<p align="center">
  <a href="https://virtx.sh/docs"><img src="https://img.shields.io/badge/docs-eng-5a9cae" alt="Documentation"></a>
  <a href="https://discord.gg/27rx3EJy3P"><img src="https://img.shields.io/badge/Discord-7289DA?logo=discord&logoColor=white" alt="Discord"></a>
  <a href="https://x.com/brekkylab"><img src="https://img.shields.io/badge/X-000000?logo=x&logoColor=white" alt="X"></a>
</p>

<p align="center">
  <a href="https://github.com/brekkylab/virtx/blob/main/README.md">English</a> · <a href="https://github.com/brekkylab/virtx/blob/main/README.zh-Hans.md">简体中文</a> · <a href="https://github.com/brekkylab/virtx/blob/main/README.zh-Hant.md">繁體中文</a> · <a href="https://github.com/brekkylab/virtx/blob/main/README.ja.md">日本語</a> · <b>한국어</b>
</p>

<br>

virtx는 AI 에이전트를 위한 microVM 샌드박스입니다.
내 코드에서 샌드박스를 만들고, 그 위에 사용자에게 줄 앱을 만들 수 있습니다.

샌드박스는 일회용 Linux VM으로, 내 컴퓨터, 직접 운영하는 서버, 또는 virtx cloud에서 돌릴 수 있습니다.
AI 에이전트가 스스로 판단해 실행하는 명령처럼 내 컴퓨터에서 돌리고 싶지 않은 것을 그 안에서 실행합니다.
샌드박스 안에서 설치하거나 바꾼 것은 샌드박스를 지우면 모두 사라지고, 남겨 둔 볼륨에 기록한 것만 그대로 남습니다.

virtx로 앱을 만들면 그 앱의 사용자도 샌드박스를 씁니다.
각 사용자의 샌드박스를 무엇으로 만들지 내 프로젝트에 패키지로 두면, 앱이 그 패키지로 사용자마다 자기만의 샌드박스를 만들어 줍니다.
그 사이에 내가 운영할 백엔드는 없습니다.

<p align="center">
  <img alt="The developer keeps a package on virtx and makes the app. Each app user makes a sandbox of the package from the app, and uses their own." src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/app-user-developer-virtx.svg" width="640">
</p>

## 빠르게 시작하기

> [!TIP]
> 코딩 에이전트를 쓰고 있다면 아래 명령으로 [virtx 스킬](https://github.com/brekkylab/virtx/blob/main/skills/virtx/SKILL.md)을 설치하고, 이어지는 예제 코드는 에이전트에게 맡겨 보세요.
>
> ```bash
> claude plugin marketplace add brekkylab/virtx && claude plugin install virtx@brekkylab
> codex plugin marketplace add brekkylab/virtx && codex plugin add virtx@brekkylab
> ```

아래 예제는 모두 `jq`가 들어 있는 이미지를 빌드하고, 그 이미지로 샌드박스를 띄워 명령을 실행한 뒤 출력을 보여 줍니다.

### 로컬

`Client.spawn()`이 로컬 서버를 알아서 띄워 줍니다.

<details open>
<summary><b>Python</b></summary>

```sh
pip install virtx
```

```python
import asyncio

from virtx import Client, Recipe


async def main() -> None:
    async with Client.spawn() as client:
        recipe = Recipe("alpine:latest").run("apk add --no-cache jq")
        # RUN --mount=type=secret,id=npm → build_image(recipe, tag, secrets={"npm": token})
        await client.build_image(recipe, "jq:latest").complete(print=True)

        sandbox = await client.create_sandbox("jq:latest")
        try:
            cmd = ["sh", "-c", """echo '{"hello": "virtx"}' | jq -r .hello"""]
            code = await sandbox.exec(cmd).complete(print=True)
            print("exited", code)
        finally:
            await sandbox.remove()


asyncio.run(main())
```

</details>

<details>
<summary><b>Node</b></summary>

```sh
npm install @brekkylab/virtx
```

```js
const { Client, Recipe } = require('@brekkylab/virtx')

async function main() {
  const client = Client.spawn()
  try {
    const recipe = new Recipe('alpine:latest').run('apk add --no-cache jq')
    // RUN --mount=type=secret,id=npm → buildImage(recipe, tag, { npm: token })
    await client.buildImage(recipe, 'jq:latest').complete({ print: true })

    const sandbox = await client.createSandbox('jq:latest')
    try {
      const cmd = ['sh', '-c', `echo '{"hello": "virtx"}' | jq -r .hello`]
      const code = await sandbox.exec(cmd).complete({ print: true })
      console.log('exited', code)
    } finally {
      await sandbox.remove()
    }
  } finally {
    await client.close()
  }
}

main()
```

</details>

<details>
<summary><b>Rust</b></summary>

```sh
cargo add virtx
cargo add tokio --features macros,rt-multi-thread
```

```rust
use virtx::{Client, Recipe, SandboxCreateArgs, SandboxExecArgs};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::spawn_virtx([] as [&str; 0]).await?;

    let recipe = Recipe::new("alpine:latest").step("apk add --no-cache jq");
    // RUN --mount=type=secret,id=npm → build_image_with_secrets(recipe, tag, secrets)
    client.build_image(recipe, "jq:latest").complete(true).await?;

    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new("jq:latest"))
        .await?;
    let cmd = ["sh", "-c", r#"echo '{"hello": "virtx"}' | jq -r .hello"#];
    let code = sandbox.exec(&SandboxExecArgs::new(cmd)).complete(true).await?;
    println!("exited {code}");
    sandbox.remove().await?;
    Ok(())
}
```

</details>

### 원격

[직접 서버 운영하기](https://virtx.sh/docs/tutorials/self-hosting/)를 따라, 직접 관리하는 머신에 `virtx-server-tcp`를 설치하고 설정합니다.

`uvx`나 `npx`로 설치 없이 실행되는 `virtx` 명령으로 한 번 로그인한 뒤, `Client.spawn()` 대신 그것이 출력하는 토큰으로 접속합니다.
나머지는 로컬 예제와 같습니다.

```sh
uvx virtx login https://virtx.example                 # uv가 없다면 pipx run virtx

# 또는

npx -y @brekkylab/virtx login https://virtx.example
```

`virtx`를 설치해 쓰려면 [CLI](https://virtx.sh/docs/reference/cli/#installing)를 참고하세요.

<details open>
<summary><b>Python</b></summary>

```python
from virtx import Client, CommandAuth

client = Client.connect(
    "https://virtx.example",
    CommandAuth("uvx", ("virtx", "token", "--json")),
)
```

</details>

<details>
<summary><b>Node</b></summary>

```js
const client = Client.connect(
  'https://virtx.example',
  { type: 'command', program: 'npx', args: ['-y', '@brekkylab/virtx', 'token', '--json'] }
)
```

</details>

<details>
<summary><b>Rust</b></summary>

```rust
use virtx::Auth;

let client = Client::connect(
    "https://virtx.example",
    Auth::Command { program: "uvx".into(), args: vec!["virtx".into(), "token".into(), "--json".into()] },
    None,
)?;
```

</details>

## 주요 기능

- **신뢰할 수 없는 코드는 내 컴퓨터 밖에서:** 샌드박스는 모두 자체 커널을 가진 microVM이라 네임스페이스 수준이 아니라 하이퍼바이저 수준에서 격리되고, 네트워크도 완전히 끊을 수 있습니다.
- **밀리초 단위 부팅:** 새 샌드박스가 35ms 만에 명령을 실행할 준비를 마칩니다(M3 Pro Mac, vCPU 1개, 메모리 128MB 기준).
- **무엇이든 들여오고, 무엇이든 안에서 실행:** 샌드박스 안의 에이전트가 내 컴퓨터의 브라우저, Android 기기, 데이터베이스 같은 서비스를 그대로 쓸 수 있습니다. 샌드박스가 닿는 곳은 내가 열어 준 서비스뿐입니다. 자세한 내용은 [로컬 포트](https://virtx.sh/docs/tutorials/networks-ports/#a-port-on-local)를 참고하세요.
- **AI 에이전트 개발에 최적화된 샌드박스:** RAG, 브라우저 사용, GUI 자동화 같은 AI 에이전트 작업을 샌드박스에서 바로 할 수 있습니다. 자세한 내용은 [RAG](https://virtx.sh/docs/guides/implementing-rag/), [브라우저 사용](https://virtx.sh/docs/guides/browser/), [GUI 프로그램](https://virtx.sh/docs/guides/gui-programs/) 가이드를 참고하세요.
- **외부 컨텍스트 가져오기:** Notion, Google Drive, OneDrive를 샌드박스에 평범한 파일처럼 마운트할 수 있습니다.
- **GPU 사용:** Linux, macOS, Windows에서 호스트의 GPU를 반가상화해, 샌드박스 안에서 딥러닝 모델을 돌리거나 그래픽 작업을 할 수 있습니다.
- **어디서든 실행:** 어떤 클라이언트든 어느 호스트의 어떤 서버와도 함께 쓸 수 있고, 로컬 서버에서 원격 서버나 클라우드로 옮길 때도 코드 한 줄만 바꾸면 됩니다.
  - **클라이언트:** <img src="https://cdn.simpleicons.org/python" width="16"/> Python · <img src="https://cdn.simpleicons.org/nodedotjs" width="16"/> Node · <img src="https://cdn.simpleicons.org/rust/000000/ffffff" width="16"/> Rust
  - **서버:** 💻 로컬 (stdio) · 🖥️ 원격 (tcp) · ☁️ 클라우드
  - **호스트:** <img src="https://cdn.simpleicons.org/linux/000000/ffffff" width="16"/> Linux · <img src="https://cdn.simpleicons.org/apple/000000/ffffff" width="16"/> macOS · <img src="https://cdn.jsdelivr.net/gh/devicons/devicon/icons/windows11/windows11-original.svg" width="16"/> Windows
- **에이전트를 앱으로 배포:** virtx로 앱을 만들어 사용자에게 배포하면, 사용자마다 자기만의 샌드박스를 받고, 따로 운영할 백엔드도 필요 없습니다. 자세한 내용은 [앱 만들기](https://virtx.sh/docs/tutorials/app-client/)를 참고하세요.
- **설정은 최소한으로:** 패키지만 설치하면 바로 실행할 수 있고, Docker도 따로 띄워 둘 데몬도 필요 없습니다.
- **어떤 에이전트 프레임워크와도:** 샌드박스는 여느 도구와 같아서 어떤 프레임워크나 코딩 에이전트에서든 쓸 수 있습니다. 오픈소스 에이전트 SDK인 [Ailoy](https://ailoy.co/agent-sdk/)도 그중 하나입니다.

## 요구 사항

### 클라이언트

쓰는 언어에 맞춰 확인하세요.

- **Python:** 3.11 이상
- **Node:** 22 이상
- **Rust:** 1.89 이상

### 서버

virtx 서버를 실행하는 머신에 필요한 조건입니다.
게스트는 항상 Linux입니다.

#### 하이퍼바이저

- **Linux**: KVM을 지원하는 커널, 내 사용자 계정으로 접근할 수 있는 `/dev/kvm`, 펌웨어에서 켜 둔 하드웨어 가상화가 필요합니다.
  KVM은 요즘 커널 대부분에 기본으로 들어 있어서 보통은 따로 설치할 것이 없습니다.
- **macOS**: Apple 실리콘만 지원합니다.
  VM은 OS에 내장된 `Hypervisor.framework` 위에서 돌아가므로 따로 설치하거나 켤 것이 없습니다.
- **Windows**: Windows 11 이상, x86_64만 지원합니다.
  VM은 Windows 하이퍼바이저 플랫폼(Windows Hypervisor Platform) 위에서 돌아갑니다.
  이 기능이 꺼져 있다면 관리자 권한 PowerShell에서 아래 명령을 실행한 뒤 재부팅하세요.

  ```powershell
  Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
  ```

#### GPU (선택)

GPU를 쓰는 샌드박스에만 필요합니다.
호스트에 Vulkan 로더가 있어야 합니다.
게스트 쪽 Vulkan은 모든 샌드박스에 함께 들어 있어서 이미지에는 필요 없습니다.
자세한 내용은 [GPU 사용하기](https://virtx.sh/docs/tutorials/using-gpus/)를 참고하세요.

## 동작 방식

### 클라이언트-서버 구조

virtx는 클라이언트-서버 구조로 동작합니다.
클라이언트인 내 코드가 virtx 서버에 무엇을 실행할지 알려 주면, 서버가 그것을 VM에서 실행하고 결과를 돌려줍니다.

<p align="center">
  <img alt="virtx 클라이언트는 같은 머신의 로컬 서버, 다른 머신의 원격 서버, virtx가 호스팅하는 클라우드 서버 중 어디에나 접속합니다." src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/client-server.svg" width="640">
</p>

서버는 내 코드와 같은 머신이나 다른 머신에서 직접 운영할 수도 있고, 대신 호스팅해 주는 virtx cloud를 쓸 수도 있습니다.
어느 쪽이든 클라이언트와 서버는 같은 HTTP 프로토콜로 통신하며, 달라지는 것은 전송 방식뿐입니다.

| | 로컬 | 원격 | 클라우드 |
| --- | --- | --- | --- |
| 서버 | `virtx-stdio` | `virtx-server-tcp` | virtx cloud |
| 실행 위치 | 클라이언트 프로세스의 자식 프로세스 | 클라이언트와 떨어진 다른 머신의 데몬 | virtx가 대신 운영하는 머신 |
| 전송 방식 | stdio를 통한 HTTP | TCP를 통한 HTTP | HTTPS |
| 준비할 것 | 설치할 것도, 계속 띄워 둘 것도 없음 | 서버를 띄우고 사용자마다 토큰 발급 | 로그인 후 API 키 생성 |
| 이럴 때 | 지금 작업하는 머신에서 VM을 돌릴 때 | 더 큰 머신이 필요하거나 팀이 호스트 하나를 함께 쓸 때 | 내 하드웨어 없이 VM을 돌릴 때 |

각 VM은 libkrun 기반 microVM으로, 호스트의 하드웨어 가상화(Linux는 KVM, macOS는 Hypervisor.framework, Windows는 Windows 하이퍼바이저 플랫폼) 위에서 자체 커널로 돌아가는 Linux 게스트입니다.
그 안의 코드는 컨테이너처럼 네임스페이스로만 나뉘는 것이 아니라 하이퍼바이저로 내 컴퓨터와 분리됩니다.
게다가 microVM은 띄워야 할 펌웨어나 에뮬레이션 하드웨어가 없어서, 일반 VM에 비해 훨씬 짧은 시간 안에 부팅됩니다.

### 핵심 개념

가장 중심이 되는 리소스는 명령을 실행하는 VM인 **샌드박스**입니다.

<p align="center">
  <img alt="사용자가 샌드박스에 명령을 보내고 출력을 받습니다. 샌드박스는 읽기 전용 이미지 위에 쓰기 가능한 레이어를 겹쳐 만들어지며, 볼륨이 마운트됩니다." src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/core-concepts.svg" width="640">
</p>

샌드박스의 루트 파일시스템은 두 층을 겹친 오버레이입니다.
아래층은 읽기 전용인 **이미지**, 위층은 쓰기 내용이 기록되는 **쓰기 레이어**입니다.

이미지는 그 위에서 만든 모든 샌드박스의 출발점입니다.
Docker가 쓰는 것과 같은 OCI 이미지 형식이라서, `alpine:latest`를 비롯해 레지스트리에 있는 이미지라면 무엇이든 쓸 수 있습니다.

쓰기 레이어에는 샌드박스가 바꾼 내용이 차곡차곡 쌓입니다.
샌드박스마다 전용 쓰기 레이어가 빈 상태로 생기고, 샌드박스를 지울 때 함께 사라집니다.

루트 파일시스템과 별개로 저장 공간이 필요하다면 **볼륨**을 쓰세요.
볼륨은 쓰기 레이어와 달리 특정 경로에 읽기-쓰기 또는 읽기 전용으로 마운트하며, 여러 샌드박스에 동시에 마운트할 수도 있습니다.
샌드박스를 지워도 볼륨은 남아 있고, 볼륨의 파일은 샌드박스 없이도 코드에서 바로 읽고 쓸 수 있습니다.
Notion, Google Drive, OneDrive 같은 원격 소스도 볼륨 안에 읽기 전용으로 추가할 수 있어서, 샌드박스에서는 이것들이 그냥 파일로 보입니다.

## 문서

가이드와 API 레퍼런스는 [문서](https://virtx.sh/docs)에서 볼 수 있습니다.
Rust API는 [docs.rs](https://docs.rs/virtx)에서도 볼 수 있습니다.

## 소스에서 빌드하기

AGENTS.md의 [Building from source](https://github.com/brekkylab/virtx/blob/main/AGENTS.md#building-from-source)를 참고하세요.

## 기여하기

버그 제보, 아이디어, 풀 리퀘스트 모두 환영합니다.
PR을 올리는 방법은 [CONTRIBUTING.md](https://github.com/brekkylab/virtx/blob/main/CONTRIBUTING.md)에 정리되어 있습니다.
보안 취약점으로 보이는 것을 발견했다면 공개 이슈를 열지 말고 [SECURITY.md](https://github.com/brekkylab/virtx/blob/main/SECURITY.md)의 절차를 따라 주세요.
질문이나 만든 것 자랑은 [Discord](https://discord.gg/27rx3EJy3P)에서 나눠 주세요.

## 라이선스

Apache-2.0 라이선스를 따릅니다. 자세한 내용은 [LICENSE](https://github.com/brekkylab/virtx/blob/main/LICENSE)를 참고하세요.
