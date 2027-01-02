# 本番用の署名鍵: 作成・運用・復旧

管理 CLI の型付き配備（`kanade deploy`）を本番で使うための手順。対象は
Linux x86_64 / aarch64 と macOS arm64 の管理 CLI だけ。仕組みと設定の意味は
[成果物の配送](deployment-artifact-delivery.md)、鍵と trust state の規則は
[package manifest](package-manifest.md) を参照。

**状態: 案。本番用の鍵はまだ作っていない。** 2027-01-02 に試験用の鍵を使い、
Ubuntu 24.04 x86_64 と macOS arm64 の実機で導入・更新まで確認した。本番用の鍵、
鍵の交代・失効は実機では未確認（使い捨て環境の CI では確認済み）。

## 鍵は4種類

| 鍵 | 役割 | 置き場所 | 使う頻度 |
| --- | --- | --- | --- |
| root 鍵 | 「どの publisher 鍵を信じるか」に署名する | **ネットワークにつながない媒体** | 90 日以内に 1 回 |
| publisher 鍵 | リリースした CLI に署名する | 管理者のパスワードマネージャー | リリースを配るとき |
| コマンド署名鍵 | Backend の命令に署名する | Backend ホストの中だけ | 常時（自動） |
| 端末の報告鍵 | 端末の報告に署名する | その端末の中だけ | 常時（自動） |

4つは必ず別の鍵にする。

漏れたときの影響:

- **root 鍵**: 攻撃者が自分の publisher 鍵を信じさせられる。全端末で root の登録をやり直す。
- **publisher 鍵**: 偽の CLI に署名できる。ただし配るには、Backend の operator 権限か
  コマンド署名鍵も要る。root 鍵で失効させる。
- **コマンド署名鍵**: 端末に任意の命令を出せる。新しい鍵に替え、全端末から古い鍵を外す。
- **端末の報告鍵**: その端末になりすまして結果を報告できる。その端末の鍵だけ替える。

## 決めること

### 1. root 鍵の置き場所

| 案 | 良い点 | 弱い点 |
| --- | --- | --- |
| **A. 暗号化した USB メモリ 2 本**（別々の場所に保管） | 普段は PC から触れない | 90 日ごとに取り出す手間がある |
| B. パスワードマネージャーの専用項目 | 手軽 | publisher 鍵と同時に漏れうる |

**推奨は A。** B にするなら、publisher 鍵とは別の保管庫か別のアカウントに分ける。

### 2. publisher 鍵で署名する場所

| 案 | 良い点 | 弱い点 |
| --- | --- | --- |
| **A. 管理者の PC で手作業** | 鍵が GitHub に渡らない | リリースのたびに作業する |
| B. GitHub Actions で自動 | 手間がない | リポジトリか Actions が侵害されると署名まで奪われる |

**推奨は A。** 配るリリースだけ署名すればよいので、毎回は要らない。

### 3. trust state の配り方

| 案 | 内容 |
| --- | --- |
| **A. 手で適用** | 更新のたびに Backend と各端末で 1 回ずつ適用する |
| B. 自動同期 | Backend から NATS で配る。最初の設定が多い（[設計と手順](publisher-trust-delivery.md)） |

**数台のうちは A を推奨。** trust state は署名済みの公開情報なので、2 回目以降は通常の
kanade ジョブで配ってよい。端末は、登録済みの root 鍵で署名されたものしか受け付けない。

## 期限

- trust state の有効期間は**最大 90 日**。90 日を超えるものは署名できない。
- **期限が切れると、配備は断られる。** 導入済みの CLI はそのまま動く。
- 60 日ごとに更新する（30 日の余裕を残す）。カレンダーに登録しておく。

## 手順 1: 鍵を作る

管理者の PC の PowerShell 7 で行う。鍵は 32 byte の乱数を Base64 にしたもの。
画面の録画・共有と、クリップボードの履歴・同期は切っておく。

```powershell
# 実行するたびに新しい鍵が 1 つクリップボードに入る。画面には出ない。
[Convert]::ToBase64String(
  [Security.Cryptography.RandomNumberGenerator]::GetBytes(32)) | Set-Clipboard
```

1. 1 回目の鍵を root 鍵として保管する（USB 2 本）。
2. 2 回目の鍵を publisher 鍵として保管する（パスワードマネージャー）。
3. 保管したものを開き直し、44 文字あることを確認する。
4. 公開情報を作る。鍵は非表示の入力欄に貼り付ける。

```powershell
mkdir kanade-trust; cd kanade-trust
kanade app trust-root-record > root.json        # root 鍵を貼り付ける
kanade app publisher-trust  > publisher.json    # publisher 鍵を貼り付ける
Set-Clipboard ' '
Get-Content root.json, publisher.json           # どちらも公開情報
```

`root.json` の `key_id` を紙か別の場所に控える。端末に登録するとき、これと見比べる。

## 手順 2: trust state に署名する

初回、60 日ごとの更新、鍵の交代のどれも同じ方法。`sequence` は**毎回 1 つ増やす**。

```powershell
$seq = 1                                   # 前回より 1 つ大きくする
$active  = @('publisher.json')             # 信じる publisher 鍵
$revoked = @()                             # 失効させる鍵の key_id（過去の分もすべて書く）

$now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - 60
$end = $now + 90 * 86400
[ordered]@{
  trust_set_id = 'kanade-prod'
  sequence = $seq; issued_at = $now; not_after = $end
  publishers = @($active | % {
    $p = Get-Content $_ | ConvertFrom-Json
    [ordered]@{ key_id = $p.key_id; public_key = $p.public_key
                not_before = $now; not_after = $end } } | Sort-Object key_id)
  revoked = @($revoked | Sort-Object)
} | ConvertTo-Json -Depth 5 | Set-Content "draft-$seq.json"

kanade app trust-state-sign --draft "draft-$seq.json" --out "state-$seq.json"   # root 鍵
```

`draft-*.json` と `state-*.json` は捨てずに残す。次の `sequence` と、これまでに
失効させた鍵を確かめるのに使う。`trust_set_id` は後から変えられない。

## 手順 3: 試験用の設定を片付ける（初回だけ）

試験に使った端末には試験用の root 鍵が登録されていて、そのままでは本番用を登録できない。

```sh
# kanade-amd（Backend と Agent が同居）
sudo rm -r /var/lib/kanade-agent/publisher-trust /var/lib/kanade/app-publisher-trust
sudo rm -r /root/kanade-typed-canary /opt/kanade-canary-cli

# m1air
sudo rm -r /private/var/lib/kanade-agent/publisher-trust /var/root/kanade-typed-canary
```

試験で入れた管理 CLI は消さなくてよい。本番用の鍵で署名した版に、そのまま更新できる。
CLI 0.119.0・0.120.0・0.121.0（Linux x86_64 と macOS arm64）は試験用の鍵で登録済みで、
**登録した成果物は消せず、署名し直せない。本番ではこれより新しい版を使う。**

## 手順 4: 各端末に root 鍵を登録する

**root の登録だけは kanade のジョブで行わない。** SSH か端末の前で行い、表示された
`key_id` が控えと一致することを目で確かめる。ここを省くと、署名を確かめる意味がなくなる。

```sh
# Backend（サービスのアカウントで実行する）
sudo -u kanade kanade app trust-store-provision --root-record root.json --dir /var/lib/kanade/app-publisher-trust
sudo -u kanade kanade app trust-store-apply     --state state-1.json    --dir /var/lib/kanade/app-publisher-trust

# Linux の端末
sudo kanade app trust-store-provision --root-record root.json --dir /var/lib/kanade-agent/publisher-trust
sudo kanade app trust-store-apply     --state state-1.json    --dir /var/lib/kanade-agent/publisher-trust

# macOS の端末（/var ではなく /private/var と書く）
sudo kanade app trust-store-provision --root-record root.json --dir /private/var/lib/kanade-agent/publisher-trust
sudo kanade app trust-store-apply     --state state-1.json    --dir /private/var/lib/kanade-agent/publisher-trust
```

それぞれ `kanade app trust-store-status --dir <同じ場所>` が `health:  ok` になればよい。
管理 CLI がまだない端末では、公式リリースのアーカイブを展開したものを使う。
`/usr/local/bin/kanade` へ手で置かない（Kanade が入れたものではないので、配備が断る）。

## 手順 5: コマンド署名を始める

順番が大事。**端末に公開鍵を配ってから、Backend で署名を始める。**
Linux の Backend では `command-key-generate` が使えない（Windows のレジストリに書くため）。
次のように作る。

```sh
# Backend ホスト
sudo sh -c 'umask 077; cd /etc/kanade
  openssl genpkey -algorithm ed25519 -out .k.pem
  printf "KANADE_COMMAND_SIGNING_KEY=%s\nKANADE_COMMAND_SIGNING_KID=backend-2027a\n" \
    "$(openssl pkey -in .k.pem -outform DER | tail -c 32 | base64 -w0)" > command-signing.env
  openssl pkey -in .k.pem -pubout -outform DER | tail -c 32 | base64 -w0; echo
  rm .k.pem'
```

最後に表示される公開鍵を、配備先の端末の `/etc/kanade/command-keys.json` に書く
（root 所有、0600）。Agent の再起動は要らない。

```json
[{"kid":"backend-2027a","public_key":"<表示された公開鍵>","label":"backend"}]
```

鍵を持たない端末も、これまでどおり命令を実行する。署名のない命令を断る設定
（`require-signed-commands`）は、この手順では有効にしない。

## 手順 6: 端末の報告鍵を作る

配備先の端末ごとに作る。秘密鍵は端末から出さない。

```sh
sudo sh -c 'umask 077; head -c 32 /dev/urandom | base64 | tr -d "\n" > /etc/kanade/typed-deploy-identity.key'
# 公開鍵を求める。表示される public_key の値を控える。
sudo sh -c 'kanade app publisher-trust --secret-stdin < /etc/kanade/typed-deploy-identity.key'
```

公開鍵を求めるのに `publisher-trust` を借りているだけで、publisher 鍵にはしない。

## 手順 7: 配備を有効にする

1. **NATS**: `KANADE_NATS_DEPLOYMENT_ARTIFACTS=enabled` を付けて `setup.sh` を実行し、
   `sudo systemctl kill -s HUP --kill-whom=main nats-server` で反映する。
2. **端末の `agent.toml`** に追加する（macOS は `/private/var/...`）。

   ```toml
   [publisher_trust_sync]
   enabled = false
   store_dir = "/var/lib/kanade-agent/publisher-trust"

   [typed_deploy]
   enabled = true
   ```

3. **端末の環境変数** `KANADE_TYPED_DEPLOY_IDENTITY=/etc/kanade/typed-deploy-identity.key`。
   Linux は systemd の drop-in、macOS は
   [plist の編集](deployment-artifact-delivery.md#macos-での有効化)。その後 Agent を再起動する。
4. **Backend**: 端末の公開鍵の一覧と、設定の drop-in を作って再起動する。

   ```json
   {"kanade-amd":"<公開鍵>","m1air.local":"<公開鍵>"}
   ```

   ```ini
   # /etc/systemd/system/kanade-backend.service.d/50-typed-deploy.conf
   [Service]
   EnvironmentFile=/etc/kanade/command-signing.env
   Environment=KANADE_TYPED_DEPLOY_DISPATCH=enabled
   Environment=KANADE_TYPED_DEPLOY_AGENT_KEYS=/etc/kanade/typed-deploy-agent-keys.json
   Environment=KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive
   Environment=KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR=/var/lib/kanade/app-publisher-trust
   Environment=KANADE_DEPLOYMENT_ARTIFACT_DELIVERY=enabled
   Environment=KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES=268435456
   ```

   一覧は Backend のサービスアカウントから読めるようにする（公開鍵なので 0644 でよい）。
   `backend-exclusive` は、NATS を users モードで動かしている場合だけ指定する。

端末の詳細（`GET /api/agents/<pc_id>`）の `deploy_capabilities` に `deploy_cli` が
出れば準備完了。

## 手順 8: リリースを配る

管理者の PC で行う。例は Linux x86_64。macOS は `os` を `macos`、`arch` を `aarch64`、
`distro_abi` を `darwin`、`$key` の末尾を `macos-aarch64-darwin.tar_gz`、
`--min-os-version` を `14.0` にする。

```powershell
$v = '0.123.0'; $pc = 'kanade-amd'; $f = 'kanade-x86_64-unknown-linux-musl.tar.gz'
$key = "cli/$v/linux-x86_64-musl.tar_gz"

# 1. 公式リリースを取得し、GitHub が示す SHA-256 と照合する
gh release download "v$v" -R kanadehq/kanade -p $f
$sha = (Get-FileHash $f -Algorithm SHA256).Hash.ToLower()
$want = gh api "repos/kanadehq/kanade/releases/tags/v$v" --jq ".assets[]|select(.name==`"$f`")|.digest"
if ($want -ne "sha256:$sha") { throw 'digest mismatch' }

# 2. 署名する（publisher 鍵を貼り付ける）
$id = [ordered]@{role='cli';version=$v;os='linux';arch='x86_64';distro_abi='musl';format='tar_gz'}
$id | ConvertTo-Json -Compress | Set-Content identity.json
kanade app sign-artifact --identity identity.json --package-id com.kanade.cli `
  --min-os-version 5.0 --out manifest.json $f

# 3. Backend に登録する（現在の CLI は署名付きの登録に未対応なので curl を使う）
$int = [ordered]@{sha256=$sha;size_bytes=(Get-Item $f).Length}
@{identity=$id;integrity=$int} | ConvertTo-Json -Compress -Depth 5 | Set-Content metadata.json
"header = `"Authorization: Bearer $env:KANADE_AUTH_TOKEN`"" |
  curl.exe --fail-with-body -K - -F 'metadata=@metadata.json' -F 'manifest=@manifest.json' -F "file=@$f" `
  "$env:KANADE_BACKEND_URL/api/app-artifacts"

# 4. 計画を作る
$m = (Get-FileHash manifest.json -Algorithm SHA256).Hash.ToLower()
[ordered]@{identity=$id;integrity=$int;manifest_sha256=$m} | ConvertTo-Json -Depth 5 | Set-Content artifact.json
$spec = [ordered]@{artifact_identity=$id;package_object_key=$key;artifact_sha256=$sha
  artifact_size_bytes=$int.size_bytes;package_id='com.kanade.cli';manifest_sha256=$m}
[ordered]@{id='deploy-cli';version='1';require_approval=$true
  execute=[ordered]@{kind='typed_operation';payload_version=1;timeout='5m';run_as='system'
    operation=[ordered]@{type='deploy_cli';spec=$spec}}} | ConvertTo-Json -Depth 8 | Set-Content job.json
kanade deploy plan --job job.json --artifact artifact.json --pc $pc --plan-id "cli-$v-$pc" --register

# 5. 内容を確認して配る（表示を読み、y で承認）
kanade deploy apply "cli-$v-$pc" --approve
```

**Linux の `--min-os-version` はディストリビューションの版ではなく、カーネルの版と比べる。**
`22.04` と書くと、カーネル 6.x の端末では断られる。

最初は 1 台だけに配り、`installed_verified` を確かめてから広げる。

## 定期作業（60 日ごと）

1. 手順 2 を `sequence` を増やして行う。
2. Backend と全端末で `trust-store-apply` を行う。root の登録は不要。
3. 全端末の `trust-store-status` が `ok` で、`sequence` が新しいことを確かめる。

オフラインの端末は、次につながったときに適用する。それまで配備は断られるだけで、害はない。

## 鍵を替える・なくした・漏れた

**publisher 鍵を替える（予定どおり）**: 新しい鍵を作り、新旧両方を `$active` に入れた
trust state を全端末に配る。全端末に届いてから、古い鍵を `$revoked` に入れて配る。

**publisher 鍵をなくした**: 新しい鍵を作り、古い鍵を `$revoked` に入れた trust state を配る。

**publisher 鍵が漏れた**: 先に配備を止める。Backend の drop-in から
`KANADE_TYPED_DEPLOY_DISPATCH` を外して再起動する。次に「なくした」と同じ手順を行う。
**つながっていない端末には、つなぎ直して適用するまで失効が届かない。** 失効させた鍵は
二度と使えるようにならない。その鍵で登録した成果物は配れなくなるので、新しい版で作り直す。

**root 鍵をなくした**: 今の trust state の期限までは配備できる。期限前に新しい root 鍵を作り、
全端末で登録し直す（手順 3 と同じように古い登録を消し、手順 4 を行う）。

**root 鍵が漏れた**: 配備を止め、すぐに全端末で登録し直す。publisher 鍵も替える。

**コマンド署名鍵が漏れた**: 手順 5 で新しい鍵を作り、端末の `command-keys.json` に新旧両方を
書く。Backend を新しい鍵に切り替えたら、**すぐに古い鍵を全端末から消す**。

## 配備を止める

| 止めたいもの | 方法 |
| --- | --- |
| 1 つの配備 | `POST /api/deploy-plans/<plan-id>/revoke` |
| 新しい配備すべて | Backend の drop-in を外して再起動 |
| 特定の端末への配備 | その端末の `[typed_deploy] enabled = false` にして Agent を再起動 |

すでに始まったインストールは、完了するか元に戻るまで止まらない。

## 手間を減らすための残作業

- `kanade app publish-artifact` を署名付きの登録に対応させる（手順 8 の curl をなくす）
- 署名済みの成果物から計画を作れるようにする（手順 8 の `job.json` と `artifact.json` をなくす）
- trust state の期限が近いことを画面で知らせる
