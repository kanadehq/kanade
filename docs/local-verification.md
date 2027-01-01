# ローカル検証の補足

Rust gate は `magi.toml` の既存の 5 コマンドを維持する。e2e は
`python3 scripts/ci/magi-e2e.py` で、既存の publication/store、manifest、
trust/admission、CLI テストを実行する。stage 2a/2b は各
`module::tests::` を個別指定する。Python 3.11 以上（native package fixture が tomllib を使用）、Rust、CI と同版の
`nats-server`、loopback の bind/connect 権限が必要。
Go は .tool-versions と integration.yml に指定した 1.27.2 を使用する。
Python は子プロセスにもサポート版が選ばれる環境で起動する。
mise 環境では `.tool-versions` が対応版の Python も固定するため、
`mise install` で用意し、worktree 内の `python3` がその版を選ぶことを確認する。
常駐 magi worker の検証でもこの worktree 単位の選択を使い、起動元だけに
設定した一時的な `MISE_PYTHON_VERSION` に依存しない。グローバルの既定値は変更しない。

broker は既存 fixture が一時的に起動し、実 fleet には接続しない。
`KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive` は子プロセスに設定する。

runner は `integration.yml` の `NATS_SERVER_VERSION` を読み、その版の
broker を `target/magi-tools/nats/<version>/<platform>/bin` に準備する。
一致する PATH 上の既存バイナリをコピーするか、GitHub の公式リリースから
固定版を取得する。グローバルにインストールされた別の版は変更しない。
キャッシュは版・OS・arch ごとに分離し、子テストの PATH の先頭にだけ追加する。
起動直前の版照合は子 PATH から実行ファイルを明示的に解決する。
Windows では subprocess の env 指定だけでは親 PATH による実行ファイル検索を変更できない。
既存キャッシュも取得直後のバイナリも実行版を照合し、不一致は失敗にする。
取得失敗、未対応ホストも失敗であり、テストのスキップには置き換えない。

ネットワークが制限された環境では、事前取得した同版のバイナリを指定する。
指定ファイルも固定版との一致が必須で、不正なら別の取得先へフォールバックしない。

```sh
KANADE_TEST_NATS_SERVER=/path/to/pinned/nats-server python3 scripts/ci/magi-e2e.py
```

初回準備後は、通常の `python3 scripts/ci/magi-e2e.py` がキャッシュを使う。
loopback の bind/connect 権限は引き続き必要。
各コマンドの `running N tests` と
`test result: ok. N passed` を集計し、成功が 0 件、ignored が残る、
harness ごとの件数が一致しない場合も失敗にする。Cargo の終了コードが
非ゼロなら、その失敗を保持する。次の回帰テストは外部サービス不要。
`integration.yml` は strict UTF-8 で読み、Cargo/Rust および NATS の
子プロセス出力は UTF-8 としてデコードする（不正なバイトは置換）。
CLI の標準出力・標準エラーは既存の文字コードを維持し、表現できない文字は
エスケープする。回帰テストは UTF-8 モードを無効にした子 Python と
CP932 の標準出力で、版照合、実子プロセスの出力、件数判定と終了コードを確認する。
暗黙のエンコーディング指定漏れは `EncodingWarning` をエラー化して検出する。

```sh
python3 -m unittest discover -s scripts/ci -p test_magi_e2e.py
```

## ARM64 Linux の ABI

ホスト上の gate が成功しても、`aarch64-unknown-linux-musl` の型幅は検証されない。
Linux ARM64 の `libc::stat.st_nlink` は musl / glibc ともに `u32` で、
x86-64 Linux の `u64` とは異なる。`native_install/fs.rs` は ARM64 の値を
`u64` に拡張して `Stat.nlink` に保持する。複数のハードリンクを持つロックの
拒否は維持し、リンク数を切り詰めたり判定を省略したりしない。
全バイナリのリリース検証には `release.yml` と同じ ARM64 Linux の musl
ツールチェーンが必要。別ホストでの対象モジュールの cross-check は ABI の
型検証であり、ARM64 上での実行やワークスペース全体のリンク成功とは区別する。

## 空の検証を記録した run の根拠

次の保存済み `run.json` を読み取り専用で確認した。すべて
`config.verify.gate=[]`、`config.verify.e2e=[]`、`gate_ran=true`、
`gate=[]` だった。

| stage | run ID | base commit |
| --- | --- | --- |
| 1b | `20261020-042223-2f3d` | `ac4e4c6857718d04cdb013bc6b30a0b78b66ea83` |
| 2a | `20261020-082352-6dc2` | `07c7a7260fd1470b6a56b1749d46fdda8556ef3d` |
| 2b | `20261020-191934-45e8` | `dc437d63618bdafc74e40ccb9680e1e7fac1a2ae` |

各 base の Git tree には `magi.toml` も `.magi/` も存在しない。
`15fea926` で初めて repo 設定が追加されたため、base から抽出する
repo layer に、その run 自身で追加した設定は含まれなかった。
`gate_ran=true` だけではコマンド実行を示さず、空のローカル検証は
public CI やコードレビューの未実施を意味しない。
この証拠は repo layer の設定欠落を示し、正しい設定を無視したという
上流の不具合の証拠にはならない。現在の launcher の取得済み base は
`65f6be313c214133a8ec0849bc24aeee158e0712` であり、この履歴上の
base と区別する。今回も machine 設定と保存済み run は変更していない。

## 修正後の discovery とレイヤー合成の確認

review round 1 では `magi 0.173.0` の `magi doctor` を実行した。
このコマンドは fetch や run 開始をせず、`Config::discover` で解決した
レイヤーと実効 `verify` を表示する。通常の
`magi doctor --repo . --no-color` は終了 0 だったが、抽出元は
launcher 固定 base `65f6be313c214133a8ec0849bc24aeee158e0712` であり、
まだ `cargo test --doc` と旧 e2e 2 コマンドを表示した。
親 run の保存済み設定が旧設定であることとも矛盾しない。

修正候補の抽出元は `9cbbc1c5c14e8cfb7e2d3bcb36f99a2459acb571`。
固定 base を祖先に持つことを検査したうえで、次のコマンドで検証した。
一時 bare Git 管理領域の `refs/remotes/origin/main` のみを候補コミットに
設定し、既存オブジェクトを読み取り専用で参照する。追加の checkout、
worktree、ローカル branch は作らず、実際の共有 ref、機械設定、保存済み
run は変更しない。`--config` や `MAGI_CONFIG_DIR` の上書きも使わない。
これは候補が上流に入った場合の抽出経路の検証であり、実際の upstream
が更新されたという主張ではない。

```sh
python3 - <<'PY'
import os
from pathlib import Path
import subprocess
import tempfile

repo = Path.cwd()
def git(*args, env=None):
    return subprocess.check_output(
        ['git', *args], cwd=repo, env=env, text=True).strip()

base = '65f6be313c214133a8ec0849bc24aeee158e0712'
commit = '9cbbc1c5c14e8cfb7e2d3bcb36f99a2459acb571'
subprocess.run(['git', 'merge-base', '--is-ancestor', base, commit], check=True)
objects = Path(git('rev-parse', '--path-format=absolute',
                   '--git-common-dir')) / 'objects'
with tempfile.TemporaryDirectory(prefix='kanade-discovery-') as tmp:
    admin = Path(tmp) / 'git'
    subprocess.run(['git', 'init', '--bare', str(admin)],
                   check=True, capture_output=True)
    (admin / 'objects/info/alternates').write_text(str(objects) + '\n')
    env = dict(os.environ, GIT_DIR=str(admin), GIT_WORK_TREE=str(repo))
    git('update-ref', 'refs/remotes/origin/main', commit, env=env)
    git('symbolic-ref', 'refs/remotes/origin/HEAD',
        'refs/remotes/origin/main', env=env)
    result = subprocess.run(
        ['magi', 'doctor', '--repo', str(repo), '--no-color'],
        env=env, text=True, capture_output=True)
    print(result.stdout)
    print(result.stderr)
    print('doctor exit:', result.returncode)
    assert result.returncode == 0
    layers = list((admin / 'magi/config').rglob('magi.toml'))
    assert len(layers) == 1
    assert str(layers[0]) in result.stdout
    assert layers[0].read_bytes() == subprocess.check_output(
        ['git', 'show', f'{commit}:magi.toml'])
PY
```

終了 0。読み込まれたレイヤーの順序は、実際の機械設定
`magi/config.toml` → 一時 Git 管理領域の
`magi/config/9cbbc1c5c14e8cfb7e2d3bcb36f99a2459acb571-<repo-path-hash>/magi.toml`
だった。候補 tree に `.magi/config.toml` はなく、`magi.toml` に
`include` 宣言もないため、追加レイヤーはない。抽出された設定の bytes は
`git show <候補コミット>:magi.toml` と一致した。以下は doctor の出力から
実効設定部分をそのまま抜粋したもの。

```text
verify.e2e   python3 scripts/ci/magi-e2e.py
verify.gate  cargo check --all-targets && cargo test --all-targets && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo check --locked --all-targets
```

したがって修正設定は cwd からの直接読み込みだけでなく、現行 magi の
remote-tracking ref → コミット抽出 → 機械/repo レイヤー合成で利用できる。
この経路で設定が無視される上流 magi 不具合は再現しなかった。
既存 run の有効設定はこの確認では書き換わらず、実際の base に候補が
含まれるまでは通常の discovery は旧設定を返す。
doctor はコマンドの発見・合成の検証であり、gate/e2e の成功を示さない。
テスト実行結果と NATS の blocker は下記のとおりで、全体検証と最終 gate
の再実行は親 run が所有する。

## ホストで代替できない CI 範囲

- Apple Silicon macOS の `client-macos.yml` は
  `sh scripts/build-client-macos.sh` による production release bundle、
  ad-hoc codesign、macOS 14 最低版の検査、
  `python3 -I scripts/ci/test_client_macos_pkg.py` による `.pkg` 構造検証・再現性回帰、
  `SKIP_APP_BUILD=1 sh scripts/build-client-macos-pkg.sh` による未署名 payload-only `.pkg` 生成、および
  `cargo test --locked -p kanade-client --all-targets` を実行する。
  `python3 -I scripts/ci/test_client_macos_pkg.py` の純 Python パーサ・fixture 試験は
  Python 3.11+ があれば Windows を含む非 macOS ホストでも実行できるが、
  ネイティブ試験（`pkgbuild` / `productbuild` / `codesign` / `lsbom` / `pkgutil` と
  同一 `.app` からの 2 回生成再現性）はスキップされ、スキップは未検証として扱う。
  通常の debug Rust gate や純 Python 試験だけで macOS bundle / `.pkg` のネイティブ検証完了とは扱わない。
- Linux の `web.yml` は Chromium と OS 依存ライブラリを入れて
  Playwright component screenshot テストを実行する。macOS の実行結果は
  Linux の screenshot baseline を保証しない。
- Windows のサービス・session・ACL・installer・GUI の分岐、
  `client-macos.yml` の Windows client check/test は Windows で確認する。
  macOS gate では Windows のサービス動作を検証できない。
- `integration.yml` の OS matrix による offline boot、NATS 認証切替、
  role conformance、PowerShell/deploy-script テストも別の範囲である。
  focused publication e2e で全 integration の成功とは扱わない。
- 署名済み typed deployment の Agent 側（#1725）のうち、installer を実際に
  動かす試験（`native_install::tests::typed_deploy::` と
  `typed_deploy::tests::accepted::`）は Linux x86_64 / aarch64 と macOS arm64
  でだけ build・実行される Unix 限定の試験で、Windows の magi gate では 0 件に
  なる。Windows では opt-in の fail-closed、refusal、ledger の typed record と
  結果の分類だけを実行する。実 Agent プロセスが固定版 nats-server 2.14.3 と
  installer 生成の権限で署名済みコマンドを受け取り、配信 store から取得して
  使い捨て root に導入する 1 件
  （`nats_role_conformance` の `typed_deploy::`、`--ignored`）は Linux 限定。
  `scripts/ci/magi-e2e.py` は Unix ホストでこれらを独立した非空の harness として
  実行し、`integration.yml` の Unix 段も 0 件や ignored を失敗にする。
  Windows ホストでの magi 実行ではどちらも未実施で、macOS 段と Linux の
  broker 経由 e2e は CI でのみ確認される。
- Agent から固定の本番配置先へ入れる変更（#1726）の Unix 限定試験
  （`native_install::production::`、`native_install::tests::linux::production_policy::`、
  `native_install::fs::tests` の lock 試験、`typed_deploy_production::` の実 release Agent e2e と
  `scripts/ci/typed_deploy_production.py`）は Windows の magi gate では実行されない。
  e2e は `typed-deploy-production.yml` が GitHub-hosted の使い捨て runner
  （Linux x86_64 / arm64、macOS arm64）で、公式リリース 2 本のピンを使って実行する。
  `native_install::txn::lock_tests`（二重 lock の順序・期限共有・timeout 時の解放）も
  Unix 限定で、Windows の magi gate では実行されない。macOS 固有の分岐（`/var` link、
  `fstatfs` の mount flag）と実電源断・実 fleet ホストはどのローカル検証でも未実施である。
- editorconfig、coverage、ライセンス・notice・SBOM、docs の専用ジョブは
  引き続き CI 側の確認が必要。既存 workflow の必須検査は変更しない。

## 過去の移植時の検証（当時の CI ピン: 2.14.1）

runner の unittest は 6 件成功（終了 0）。`git diff --check` も終了 0。
設定された e2e コマンドは起動したが、`/opt/homebrew/bin/nats-server` が
2.15.0、CI ピンが 2.14.1 のため版照合で終了 1 になった。Rust の
publication/store・manifest・trust/admission テストには到達していない。
当時は launcher 環境に CI ピンと同版の NATS を用意する必要があった。
上記は過去の失敗記録であり、現在は `integration.yml` と
`tools/nats-identity/build.py` に固定された 2.14.3 を使用する。
当時の親 run が全体検証と最終 gate を所有し、この移植から別 run は起動しなかった。
