<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/brekkylab/virtx/main/assets/virtx-logo-signature-white.svg">
    <img alt="virtx" src="https://raw.githubusercontent.com/brekkylab/virtx/main/assets/virtx-logo-signature-black.svg" width="352" style="max-width: 50%;">
  </picture>
</p>

<h3 align="center">AIエージェントのためのmicroVMサンドボックス</h3>

<p align="center">Dockerもデーモンも、セットアップは不要です。</p>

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
  <a href="https://github.com/brekkylab/virtx/blob/main/README.md">English</a> · <a href="https://github.com/brekkylab/virtx/blob/main/README.zh-Hans.md">简体中文</a> · <a href="https://github.com/brekkylab/virtx/blob/main/README.zh-Hant.md">繁體中文</a> · <b>日本語</b> · <a href="https://github.com/brekkylab/virtx/blob/main/README.ko.md">한국어</a>
</p>

<br>

virtxは、AIエージェントのためのmicroVMサンドボックスです。
自分のコードからサンドボックスを作り、その上にユーザー向けのアプリを作れます。

サンドボックスは使い捨てのLinux VMで、手元のマシン、自分で運用するサーバー、またはvirtx cloudで動かせます。
AIエージェントが自分の判断で実行するコマンドのように、手元で動かしたくないものをその中で実行します。
サンドボックスの中でインストールしたものや変更した内容は削除すると消え、残るのは保存しておいたボリュームに書き込んだものだけです。

virtxでアプリを作ると、そのアプリのユーザーもサンドボックスを使えます。
各ユーザーのサンドボックスの中身をプロジェクトにパッケージとして置いておけば、アプリがそこからユーザーごとに専用のサンドボックスを作ります。
間に自分で運用するバックエンドは要りません。

<p align="center">
  <img alt="The developer keeps a package on virtx and makes the app. Each app user makes a sandbox of the package from the app, and uses their own." src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/app-user-developer-virtx.svg" width="640">
</p>

## クイックスタート

> [!TIP]
> コーディングエージェントを使っているなら、次のコマンドで[virtxスキル](https://github.com/brekkylab/virtx/blob/main/skills/virtx/SKILL.md)をインストールすれば、この後のサンプルコードはエージェントが書いてくれます。
>
> ```bash
> claude plugin marketplace add brekkylab/virtx && claude plugin install virtx@brekkylab
> codex plugin marketplace add brekkylab/virtx && codex plugin add virtx@brekkylab
> ```

どのサンプルも、`jq`入りのイメージをビルドし、そのイメージからサンドボックスを起動してコマンドを実行し、出力を表示します。

### ローカル

`Client.spawn()`がローカルサーバーを自動で起動します。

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

### リモート

[自分でサーバーを運用する](https://virtx.sh/docs/tutorials/self-hosting/)に従って、自分で管理するマシンに`virtx-server-tcp`をセットアップします。

`uvx`または`npx`でインストールせずに実行できる`virtx`コマンドで一度サインインし、`Client.spawn()`の代わりに、それが出力するトークンで接続します。
それ以外はローカルの例と同じです。

```sh
uvx virtx login https://virtx.example                 # uvがなければ pipx run virtx

# または

npx -y @brekkylab/virtx login https://virtx.example
```

`virtx`をインストールして使う場合は[CLI](https://virtx.sh/docs/reference/cli/#installing)を参照してください。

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

## 特長

- **信頼できないコードを手元から切り離す:** サンドボックスはすべて独自のカーネルを持つmicroVMで、名前空間だけでなくハイパーバイザーによって隔離され、ネットワークを完全に遮断することもできます。
- **ミリ秒単位で起動:** 新しいサンドボックスは35msでコマンドを実行できる状態になります(M3 Pro Mac、vCPU 1つ、メモリ128MBの場合)。
- **何でも取り込み、何でも中で実行:** サンドボックス内のエージェントが、手元のブラウザ、Androidデバイス、データベースなどのサービスをそのまま使えます。サンドボックスが届くのは、あなたが開いたサービスだけです。詳しくは[ローカルのポート](https://virtx.sh/docs/tutorials/networks-ports/#a-port-on-local)を参照してください。
- **AIエージェント開発に最適化:** RAG、ブラウザ操作、GUI自動化といったAIエージェントの作業を、サンドボックスですぐに行えます。詳しくは[RAG](https://virtx.sh/docs/guides/implementing-rag/)、[ブラウザ操作](https://virtx.sh/docs/guides/browser/)、[GUIプログラム](https://virtx.sh/docs/guides/gui-programs/)のガイドを参照してください。
- **外部のコンテキストを取り込む:** Notion、Google Drive、OneDriveを普通のファイルとしてサンドボックスにマウントできます。
- **GPUを使う:** Linux、macOS、WindowsでホストのGPUを準仮想化しているので、サンドボックス内でディープラーニングのモデルを動かしたり、グラフィックスの処理をしたりできます。
- **どこでも動く:** どのクライアントも、どのホスト上のどのサーバーとも組み合わせられ、ローカルサーバーからリモートやクラウドへの切り替えも1行の変更で済みます。
  - **クライアント:** <img src="https://cdn.simpleicons.org/python" width="16"/> Python · <img src="https://cdn.simpleicons.org/nodedotjs" width="16"/> Node · <img src="https://cdn.simpleicons.org/rust/000000/ffffff" width="16"/> Rust
  - **サーバー:** 💻 ローカル (stdio) · 🖥️ リモート (tcp) · ☁️ クラウド
  - **ホスト:** <img src="https://cdn.simpleicons.org/linux/000000/ffffff" width="16"/> Linux · <img src="https://cdn.simpleicons.org/apple/000000/ffffff" width="16"/> macOS · <img src="https://cdn.jsdelivr.net/gh/devicons/devicon/icons/windows11/windows11-original.svg" width="16"/> Windows
- **エージェントをアプリとして配布:** virtxでアプリを作ってユーザーに配布すれば、ユーザーごとに専用のサンドボックスが用意され、運用するバックエンドもいりません。詳しくは[アプリの作り方](https://virtx.sh/docs/tutorials/app-client/)を参照してください。
- **セットアップはほぼ不要:** パッケージを入れればすぐに使え、Dockerも常駐させるデーモンもいりません。
- **どのエージェントフレームワークでも:** サンドボックスは他のツールと同じように使えるので、どのフレームワークやコーディングエージェントからでも操作できます。オープンソースのエージェントSDK [Ailoy](https://ailoy.co/agent-sdk/) もその一つです。

## 動作要件

### クライアント

使う言語に合わせて確認してください。

- **Python:** 3.11以降
- **Node:** 22以降
- **Rust:** 1.89以降

### サーバー

ここでの要件は、virtxサーバーを動かすマシンに対するものです。ゲストは常にLinuxです。

#### ハイパーバイザー

- **Linux**: KVMに対応したカーネル、virtxを実行するユーザーが`/dev/kvm`にアクセスできること、ファームウェアで有効にしたハードウェア仮想化が必要です。KVMは最近のカーネルならほぼ標準で組み込まれているので、通常は何もインストールする必要はありません。
- **macOS**: Appleシリコンのみ対応しています。VMはOSに標準搭載の`Hypervisor.framework`上で動くので、インストールや有効化の手順は不要です。
- **Windows**: Windows 11以降、x86_64のみ対応しています。VMはWindows ハイパーバイザー プラットフォーム（Windows Hypervisor Platform）上で動きます。無効になっている場合は、管理者権限のPowerShellで次のコマンドを実行してから再起動してください。

  ```powershell
  Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
  ```

#### GPU（任意）

GPUを使うサンドボックスの場合だけ必要です。ホストにVulkanローダーを用意してください。ゲスト側のVulkanはすべてのサンドボックスに付いてくるので、イメージには不要です。詳しくは[GPUを使う](https://virtx.sh/docs/tutorials/using-gpus/)を参照してください。

## 仕組み

### クライアント・サーバーモデル

virtxはクライアント・サーバーモデルを採用しています。クライアント側のコードがvirtxサーバーに何を実行するかを伝え、サーバーがそれをVMで実行して結果を返します。

<p align="center">
  <img alt="virtxクライアントは、同じマシン上のローカルサーバー、別のマシン上のリモートサーバー、virtxがホストするクラウドのいずれにも接続できます。" src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/client-server.svg" width="640">
</p>

サーバーは、コードと同じマシンや別のマシンで自分で動かすこともできますし、マネージドサービスのvirtx cloudを使うこともできます。どちらの場合もクライアントとサーバーは同じ標準的なHTTPプロトコルで通信し、違うのは通信路だけです。

| | ローカル | リモート | クラウド |
| --- | --- | --- | --- |
| サーバー | `virtx-stdio` | `virtx-server-tcp` | virtx cloud |
| 動く場所 | クライアントプロセスの子プロセス | クライアントとは別のマシン上のデーモン | virtxが運用するマシン |
| 通信路 | stdio経由のHTTP | TCP経由のHTTP | HTTPS |
| 準備 | 不要（インストールも常駐も不要） | サーバーを起動し、ユーザーごとにトークンを発行 | サインインしてAPIキーを作成 |
| 向いている用途 | 作業中のマシンでVMを動かす | より強力なマシンを使う、チームで1台のホストを共有する | 自前のハードウェアなしでVMを動かす |

各VMはlibkrunベースのmicroVMで、ホストのハードウェア仮想化（LinuxではKVM、macOSではHypervisor.framework、WindowsではWindows ハイパーバイザー プラットフォーム）の上で独自のカーネルを動かすLinuxゲストです。中のコードは、コンテナのように名前空間で分けられているだけではなく、ハイパーバイザーによって手元のマシンから隔てられています。しかもmicroVMには初期化すべきファームウェアやエミュレートされたハードウェアがないため、通常のVMよりはるかに短い時間で起動します。

### 基本概念

中心となるリソースは、コマンドを実行するVMである**サンドボックス**です。

<p align="center">
  <img alt="ユーザーはサンドボックスにコマンドを送り、その出力を受け取ります。サンドボックスは読み取り専用のイメージに書き込み可能なレイヤーを重ねて作られ、ボリュームがマウントされます。" src="https://raw.githubusercontent.com/brekkylab/virtx/main/docs/images/core-concepts.svg" width="640">
</p>

サンドボックスのルートファイルシステムは、2つのレイヤーを重ねたオーバーレイです。下が読み取り専用の**イメージ**、上が書き込み先となる**書き込みレイヤー**です。

イメージは、そこから作られるすべてのサンドボックスの出発点です。DockerでおなじみのOCIイメージ形式なので、`alpine:latest`をはじめ、レジストリにあるイメージならどれでも使えます。

書き込みレイヤーには、サンドボックスが加えた変更が積み重なっていきます。サンドボックスごとに専用の書き込みレイヤーが空の状態で用意され、サンドボックスを削除すると一緒に消えます。

ルートファイルシステムとは別にストレージが必要なら、**ボリューム**を使います。書き込みレイヤーと違い、ボリュームは任意のパスに読み書き可能または読み取り専用でマウントして使います。1つのボリュームを複数のサンドボックスに同時にマウントすることもできます。サンドボックスを削除してもボリュームは残り、その中のファイルはサンドボックスがなくてもコードから直接読み書きできます。Notion、Google Drive、OneDriveなどのリモートソースもボリューム内に読み取り専用で追加できるので、サンドボックスからは普通のファイルとして見えます。

## ドキュメント

ガイドとAPIリファレンスは[ドキュメント](https://virtx.sh/docs)にあります。RustのAPIは[docs.rs](https://docs.rs/virtx)にもあります。

## ソースからビルドする

AGENTS.mdの[Building from source](https://github.com/brekkylab/virtx/blob/main/AGENTS.md#building-from-source)を参照してください。

## コントリビューション

バグ報告、アイデア、プルリクエストを歓迎します。PRの出し方は[CONTRIBUTING.md](https://github.com/brekkylab/virtx/blob/main/CONTRIBUTING.md)にまとめています。脆弱性の疑いがあるものを見つけた場合は、公開のissueを立てずに[SECURITY.md](https://github.com/brekkylab/virtx/blob/main/SECURITY.md)の手順に従ってください。質問や作ったものの紹介は[Discord](https://discord.gg/27rx3EJy3P)でどうぞ。

## ライセンス

Apache-2.0ライセンスです。詳しくは[LICENSE](https://github.com/brekkylab/virtx/blob/main/LICENSE)を参照してください。
