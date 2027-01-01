# 管理された publisher trust の配送設計（#1723、Stage 2d）

**Unix/Windows Backend ミラーと Linux/macOS/Windows Agent の読み取り専用同期を実装。いずれも既定無効・未配備。** Windows で有効にできるのは Backend ミラー（[Windows Backend ミラー](#windows-backend-ミラー)）、昇格した管理者による `publisher-trust-init`、Agent の読み取り専用同期。[Windows Gate 4](#windows-の-gate-4) は使い捨て環境での検証であり、Windows Agent の常駐 admission と package 取得は対象外。[SPEC §2.13.4.3](SPEC.md#21343-署名付きマニフェスト-packagemanifestjson) と [ローカル trust 契約](package-manifest.md#stage-2b-管理された-publisher-信頼と-admission) を前提とする。Stage 2d 全体の成功条件は、管理者が適用済みの署名付き state が Agent の既存ローカルストアまで届き、永続化されること。Agent の常駐 admission、plan の `manifest_sha256` 束縛、capability 広告、typed dispatch、`deploy apply`、署名付き CLI producer、Windows の汎用ストアは含まない。

**typed deploy の受信（#1724、既定無効）での使われ方**: Linux/macOS Agent の `[typed_deploy] enabled = true` は、`[publisher_trust_sync] store_dir` のストアを、署名済み `deploy_cli` コマンドで取得した package の admission と installer の handoff ごとの再確認に使う（同期そのものの有効化とは独立）。ストアの未設定・相対パスでは typed deploy は無効のまま。失効した publisher は取得後・lock 取得後にも拒否され、`refused` / `trust_revoked` で報告される。Backend からの typed コマンドの発行、capability 広告、Windows は引き続き未実装。詳細は [配送の設計](deployment-artifact-delivery.md#agent-での受信1724既定無効)。

## main との照合

Backend ミラーの実装起点 `63b46b3b` は #1791・#1793・#1794 のローカル耐久化を含む。並行する認証計測 #1598 には依存しない。[既存の app artifact API](app-artifacts.md) は、正確な manifest 原文・digest・検証鍵を条件付き `ObjectInfo` で成果物と一緒に確定する。応答喪失時は勝った試行の認可を特定し、確定が不明な chunks を回収しない。読み戻しは現在の trust を参照しない履歴証拠。これらの規則は変更しない。将来の Agent 利用認可は履歴証拠や配送完了とは別の境界である。

Agent 側の起点は #1796 を含む `77111fa4`。起動・ACL に接する #1622、macOS の起動・仕様に接する #1678、認証計測 #1598 の公開差分は取り込まず、これらの機能や権限を前提にしない。

Windows Agent の同期は `b3ad27d2`（#1824 の保護 NTFS ストアを含む main）を起点とする。
作業時点で未マージの #1830（NATS 経由の成果物配送）は `integration.yml`、`magi-e2e.py`、
`nats_role_conformance.rs` に変更を加えるが、publisher trust の broker grant は変えない。
この変更はその差分に依存せず、grant の追加も拡張もしない。

Windows Backend ミラーは `60f6a98f`（#1824 の保護 NTFS ストアと #1831 の Windows Agent 同期を含む
main）を起点とする。作業時点で未マージの #1835（Agent の typed deploy 受信）は
`integration.yml`、`AGENTS.md`、`nats_role_conformance.rs`、SPEC に変更を加えるが、
publisher trust のストア・ミラー・broker grant には触れない。この変更はその差分に依存せず、
両者の CI 手順は別のステップとして並存する。

Windows Gate 4 の起点は `c483a87a`（#1824・#1831・#1837 を含む main）。
未マージの #1810 は Windows Agent と統合試験に、#1598 は NATS 認証計測に触れるが、
どちらの差分にも依存せず、broker の許可を追加しない。

## 配送方式の選択

| 候補 | 評価 |
| --- | --- |
| **専用 JetStream KV** | 採用。最新の小さな値を Backend 停止中にも取得できる。既存 broker、ファイル永続化、キー単位の取得と revision CAS を再利用し、設定 KV と権限・保持・障害を分離できる。 |
| `fleet_config` / `agent_config` に追加 | 既存 Agent ロールの読み取りや watch と権限を共有する。設定の変更・障害・復旧を trust と分けられない。 |
| Backend HTTP または NATS request-reply | 読み取りを限定できるが、再接続した Agent の取得にも Backend が必要。新しい endpoint、認可面、稼働依存が増える。 |
| Object Store | 既存技術だが、この一値には分割転送も metadata/chunk 用の取得権限も過剰。成果物側の immutable commit とも分離する。 |

`publisher_trust` (`KV_publisher_trust`) の `current` のみ。単一 trust set、履歴 1、file storage、値は最大 64 KiB（broker/client 両方。broker の全体上限にはヘッダー分の余裕も必要）。broker TTL（個別 TTL を含む）なし、容量不足で現行値を追い出さない。専用ストリームの収容 subject は `$KV.publisher_trust.current` のみとし、source/mirror/republish は設定しない。既存 bucket の無条件 bootstrap / 必須リソース一覧には足さない。Backend は opt-in 時に構成を検証し、不適合を自動修復・置換しない。`sets.*`、watch、履歴 API、root 用 key は設けない。

### 認証と権限

* Backend ミラーと Agent 同期は独立に既定無効。Backend の opt-in は users モードと broker ACL を管理者が確認したという明示の宣言であり、環境変数やクライアント名は broker の認証証明ではない。対象 broker の `backend` / `agent` ロール資格情報を使用する。既存接続には users/token の移行用 fallback があるため、配送処理だけは既存接続ヘルパーを使ったロール専用接続（共有 token を渡さない）で分離する。接続・再接続でユーザー認証に失敗したら配送しない。既存 Agent/Backend の接続・認証選択は変えない。
* Agent publish 許可の差分は `$JS.API.STREAM.INFO.KV_publisher_trust` と `$JS.API.DIRECT.GET.KV_publisher_trust.$KV.publisher_trust.current` の完全一致だけ。既存の reply inbox を使い、追加 subscribe は不要。direct GET を有効にした構成を確認し、取得はキーを subject に含む形式のみ。`STREAM.MSG.GET` への fallback、キーを本文で選ぶ stream 単位の direct GET、別キー、`$KV.publisher_trust.>` の subscribe、watch/consumer および書込・削除・管理は許可しない。breakglass に権限を足さない。ロールは共有なのでこの公開情報の読み取りはホスト単位の機密境界ではない。カナリアの限定はローカル opt-in で行う。
* 既存の Backend ロールは広い `$KV.>` / `$JS.API.>` 権限を持つ。追加 grant は不要。この bucket への write を Backend サービス主体と信頼済み broker 管理者以外に認める構成は対象外。ミラー自身の通常操作は `current` の取得と条件付き更新だけ。broker/Backend は配送の可用性には影響するが、署名や root pin の信頼元ではない。

## Unix Backend の opt-in と初期化

`backend.toml` に以下を追加する。既定は `enabled = false`。Windows でも同じ設定を使う
（差分は [Windows Backend ミラー](#windows-backend-ミラー)）。

```toml
[publisher_trust_mirror]
enabled = true
store_dir = '/var/lib/kanade/publisher-trust-delivery'
```

`store_dir` は絶対パスで、既存の保護ディレクトリと pin・署名付き基準 state が必要。
ミラーは設定・ストアの問題で Backend の通常起動を止めない。不正なミラー設定は
通常起動時（Unix・Windows とも）には警告してミラーだけを無効にし、明示初期化ではエラーにする。設定済みの
`KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR` との分離を実体で確認できなければ、
配送用ロックを開かない。両パスをスナップショット前に検査し、既に開いた
ディレクトリの実体が差し替わった場合は、新しいディレクトリへ自動で切り替えない。
設定またはディレクトリを修正したうえで Backend を再起動する。

専用接続は `[nats].url` に `KANADE_NATS_USER=backend` と
`KANADE_NATS_PASSWORD` だけを提示する。他のユーザー名と、資格情報を含む
URL は接続前に拒否する。broker 全体の `max_payload` も、64 KiB の値と
CAS ヘッダーを収容できることを照合する。
Broker の再接続は未送信要求を引き継がず、最新のローカルスナップショットと
broker 読み取りからやり直す。設定の opt-in は users モードと ACL を管理者が
確認したという宣言であり、クライアント名は認証証拠ではない。既存接続の
移行 fallback と監査の証拠選択は変えない。

broker 管理者があらかじめ作成する専用ストリーム構成の例（通常の KV 作成が
使う wildcard subject のままでは不可）:

```json
{
  "name": "KV_publisher_trust",
  "subjects": ["$KV.publisher_trust.current"],
  "storage": "file",
  "retention": "limits",
  "discard": "new",
  "max_msgs_per_subject": 1,
  "max_msgs": -1,
  "max_bytes": 262144,
  "max_msg_size": 65792,
  "allow_direct": true
}
```

この例では値は 64 KiB 以下、`max_msg_size` に CAS ヘッダー分の余裕を取り、
`max_bytes` は現行値をより大きい後継で置換できる容量とする。TTL、
除去マーカーの保持期間、rollup、転送、変換、非同期永続化等は設定しない。
ストリームは通常起動も初期化コマンドも作成・修復しない。

管理者が空の適合ストリームと有効なローカル基準を確認した後、同じ設定と
資格情報で `kanade-backend --config <backend.toml> publisher-trust-init` を
明示実行する。初回投入は件数も最終 stream sequence もゼロの場合だけ。
既存値、削除・purge 済みの履歴、破損・構成違反は初期化条件にならない。
競合や ACK 喪失時には署名付き `current` を読み戻して照合し、一致しても
どの送信が勝ったかは断定しない。確認できなければ、再実行する前に
実際の `current` と履歴を管理者が照合する。

通常運転ではローカルの時計検査は切断中も続く。正常時の周期は 25〜35 秒、
通信の予算は 5 秒、失敗時の再試行はジッター付きで最大 60 秒。配送用 `flock` が
競合した場合はそのスナップショットを断念して次の機会に再試行する。停止時は
新しい処理を始めず進行中のローカル I/O を回収するが、送信済み CAS の
broker 側の結果までは取り消さない。配送だけ停止するには opt-in を解除して
再起動する。Backend の読み戻し確認は Agent の取得や永続化を意味しない。

## 実装済みのローカル境界

`PublisherTrustStore::publication_snapshot` は Unix の保護ストア（`open_for_publication`）と、
Windows の保護 NTFS ストアを公開元として開いたもの（`open_windows_publication`）で動作する。
`PublisherTrustStore::apply_synchronized` は Unix と明示選択した Windows の
配送用ローカルストアで動作する。どちらも既存の pin と基準 state が必要で、
rename 後にストレージ同期が失敗した場合は未確定として扱う。再受信時は
同じ値を再検証・同期し、旧値に戻さない。管理 CLI と artifact API はこれらの操作を呼ばない。

公開スナップショットと同値の同期適用は、耐久化 I/O の完了後もロック内で時計と有効期限を再検査する。同値の同期適用で、同期前の時点ですでに期限切れだが high-water が期限に達していない場合は、チェックポイントを書かずに `Expired` を返す。high-water が期限に達している場合は、可視のチェックポイントを含むファイルと親ディレクトリを同期し、失敗時は `Expired` ではなく `Storage` を返す。同期に成功しても時計が不確実なら `ClockUncertain` を返す。同期中に初めて観測した期限到達は保存し、公開や同値適用の成功を返さない。署名済み state と root pin は保持し、健全な同値の同期適用や既存の期限チェックポイントの再同期ではレコードを書き換えない。配送のローカル I/O は対象ストアの `write.lock` で直列化し、別ストアの artifact 認可が使うプロセス内ロックは取得しない。

同期で後継を適用する場合は、候補を一時ファイルに作成し、ファイルと親ディレクトリを同期してから、rename の直前に時計と有効期限を再検査する。準備中に期限へ達した候補は公開せず、その時点で確認した実時刻を基準レコードの high-water に記録して `Expired` を返す。記録に失敗した場合は `Storage` を返し、署名済みの基準 state はそのまま残る。rename は有効性の判定境界であり、その後のディレクトリ同期は耐久性の確認であって、有効期限が延びたり、確定時点以降の健全性を保証したりするものではない。配送と状態表示では壁時計と high-water をもとに期限を判定する。既存の `authorize` では、時計が許容範囲内にある場合の有効期限判定に従来どおり壁時計を使う。

ミラーを接続する際は、下記の別ストア検査を**公開スナップショットの初回呼び出し前**とストアを開き直すたびに行う。スナップショットで `flock` を取得した直後にも両パスの実体を再確認する。検査の間に別名化・消失などで分離を確認できなくなった場合は、時計チェックポイントを書き込まず配送だけを停止する。

### Windows のローカル管理ストア

既定先は `SHGetKnownFolderPath(FOLDERID_ProgramData)` が返すフォルダーの
`Kanade\publisher-trust-delivery`。`trust-store-provision`、`trust-store-apply`、
`trust-store-status` の `--dir` で、同じ検査を受ける別の絶対パスを指定できる。
初回作成は明示的な provision に限る。既定先以外では、保護された祖先を事前に用意する。
`deploy\cli` の installer ストア、成果物 API のストアと共有しない。
レジストリは小さな opt-in 設定のまま。ストアには公開 pin、署名済み state、
時刻 high-water と専用ロックだけを置き、秘密鍵は保存しない。
既存の `authorize`／`admit_package` は明示的に選択したこのストアを読める。
`verify-artifact` は従来どおり署名と完全性のみを検証し、現在の認可には使わない。

固定ローカル NTFS のルートから、削除共有なしの祖先ハンドルに対して一成分ずつ
reparse 非追従で開く。所有者、DACL、および通常ファイルの単一リンクを実体で確認する。
共有祖先で兄弟を作成できても、既存の子の削除・置換や所有者／DACL の変更を
非特権主体に許す構成は拒否する。ストアと管理対象ファイルは保護 DACL で作成し、
SYSTEM と Administrators のみが書ける。既存の不適合な所有者・DACL やファイルは
自動修復しない。CLI と長寿命の同期呼び出し元は、同じ `write.lock` の
`LockFileEx` で現在値の再読込と保存を直列化する。書き手同士の競合では Unix と
同じく先行操作のロック解放を待つ。ファイルの共有違反に対する再試行とは異なる。
既存のディレクトリを保持するプロセスでも、ロック取得後に分離を再確認し、
確認できなければ読み書きに進まない。
installer との分離は ProgramData と配送先のハンドルから得た正規名で確認するため、
公開 trust の読取に非公開 `Kanade\deploy` へのアクセス権は不要。
ロックファイルは SYSTEM と Administrators 専用で、置換も削除もしない。

保存は同じディレクトリの新規保護ファイルを完全に書き、`FlushFileBuffers` 相当で
同期してから、旧名を削除せずに、親ハンドル相対の単一 NTFS rename を行う。
pin の初回登録では既存名を上書きしない。ストアの読み取りハンドルは削除を共有し、
置換を妨げない。すでに開いていた読み手には旧レコードが見え、新規の読み手には
新レコードが見える。削除を共有しない読み手との共有違反は、旧レコードの実体が
変わっていないと確認できる場合だけ有界に待つ。同期適用では各 rename 試行直前に
既存の時計・期限検査を通す。書込を始める前に同じ物理ボリュームの flush 用
ハンドルを取得し、rename 後にボリュームの `FlushFileBuffers` が成功した場合だけ
新規書込を確定として報告する。結果不明や置換後の flush 失敗では、見えている新値を
旧版へ戻さない。同値の同期適用はファイルを書き換えず、再検証・再同期する。
通常の CLI の同値 apply は従来どおり no-op で、耐久性の再確認にはならない。

ボリューム flush は昇格が必要で、同じボリューム上の他の I/O にも影響する。
成功は Windows がボリューム flush の完了を報告したことを意味する。
Unix の親ディレクトリ `fsync` と同じメタデータ契約や、デバイスが flush を
正しく実行すること、実電源断後に新しい名前が残ることまでは保証しない。
プロセス強制終了後の読み戻しは OS とストレージが動き続ける試験であり、
電源断試験ではない。異常終了で残った一時ファイルは信頼入力として読まない。

Windows の Agent は下記の opt-in で、このストアへの読み取り専用同期だけを行う
（[Agent 同期](#agent-同期保存復旧)）。Windows の Backend は opt-in した場合に限り、
このストアを配送元として開く（[Windows Backend ミラー](#windows-backend-ミラー)）。
使い捨ての固定ローカル NTFS ホストで、昇格したシェルから以下を実行する。
Windows Integration ジョブも同じ試験を実行する。昇格を前提としない `magi-e2e` の
CLI 検証では、昇格が必要なケースとその子プロセスだけを除外する。試験は本番の
既定先や鍵を使わない。

```sh
python scripts/ci/magi-e2e.py --windows-publisher-trust
```

このモードでは昇格が必要なケースだけを実行し、各 harness の成功件数が正の値で、
実行件数と一致し、ignored が 0 件であることを確認する。保存境界、管理 CLI、
Agent 同期（`nats_role_conformance` の `publisher_trust_agent::windows::`）を
それぞれ別に集計する。Agent 同期は固定版 NATS 2.14.3 を `magi-e2e` と同じ方法で
用意し、同時適用に使う `kanade` CLI を事前にビルドする。Agent 同期は `--include-ignored`
で実行し、必須の 4 ケース（`WINDOWS_AGENT_TRUST_CASES`）がそれぞれ名前で `ok` に
なったことも確認する。`#[ignore]` が外れたり名前が変わったりしたケースが、件数の上では
一致したまま実行対象から抜けることを防ぐためである。非昇格の試験は通常の CI
と `magi-e2e` の CLI 検証（CLI のみ）で別に実行する。汎用の conformance 手順は
`--skip publisher_trust_agent::windows::` で二重実行を避ける。

このモードは Backend ミラー（`kanade-backend` の `publisher_trust_mirror::windows::`、
`WINDOWS_BACKEND_MIRROR_CASES`）も `--include-ignored` で実行し、必須ケースを名前で照合する。
続いて同時適用用の `kanade` CLI と release ビルドの Backend（debug ビルドは Windows で
主スレッドのスタックを溢れさせる）を用意し、`KANADE_CONFORMANCE_BACKEND_BIN` に後者を
指定して Agent の harness を実行する。Agent の harness には Backend ミラーから実 Agent
までの通し試験と、Backend の実 SCM 停止の試験が含まれる。

### Windows Backend ミラー

`backend.toml` の `[publisher_trust_mirror]` を Unix と共用する。既定は無効で、
無効なら Windows Backend は追加の接続を開かず、配送用ストアを読みも書きもせず、
起動と停止の経路は従来と同一（停止時に待つワーカーもない）。不正な設定・ストアは
ミラーだけを止める。`store_dir` はドライブ文字付きの絶対パスで、管理者が
`trust-store-provision` と `trust-store-apply --dir <store_dir>` で事前に用意した
保護 NTFS ストアを指定する。ワーカー、専用 backend ロール接続（共有 token への
fallback なし）、ストリームの厳密検証（修復なし）、`current` の条件付き更新、
ACK が不明な場合の読み戻し、期限切れ state を再公開しない規則、周期・通信予算・
backoff は Unix と同一の実装（`publisher_trust_mirror`）で、broker grant は増やさない。

* **公開元の開き方**: `PublisherTrustStore::open_windows_publication` はストア・pin・
  `write.lock` を作成も修復もせず、公開スナップショット以外の操作（apply、provision、
  同期適用、状態表示）を拒否する。スナップショットは共有 `write.lock`（`LockFileEx`）の
  下で pin と state を再読込・再検証し、時計をチェックポイントし、ボリューム flush で
  耐久性を確認してから、正規の署名付き bytes だけを返す。flush の失敗・不明では候補を
  返さない。
* **分離の確認**: `KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR`（設定時は存在が必須）と
  隔離 installer 領域（`%ProgramData%\Kanade\deploy`、未作成でもよい）から、
  名前の比較に加えて、開いたハンドルの実体（ボリュームシリアルと NTFS ファイル ID）で
  分離を確認する。配送先がそれらと同一、祖先、子孫のいずれかなら拒否する。
  reparse point、別名（大文字小文字違い、8.3 名、symlink・junction）も同じ実体として
  扱われるか、経路の検査で拒否される。確認は初回スナップショットの前、
  `write.lock` の取得直後、ストアを開き直すたびに行い、確認できなければ
  ミラーだけを止めて何も書かない。
* **ボリューム flush の頻度**: Agent と同じく、同じインスタンスが同じ NTFS ファイル ID・
  同じ検証済みレコードを flush 済みなら再び flush しない。flush が起きるのは、
  起動・再起動後の初回確認、CLI による置換後の初回確認（ファイル ID が変わる）、
  1 時間（`HIGH_WATER_PERSIST_SECS`）ごとの high-water チェックポイント、初めて観測した
  期限到達のチェックポイント、未確定だった記録の再確認だけ。25〜35 秒周期の同値の
  スナップショットと、CAS 直前の取り直しでは flush しない。期限到達のチェックポイントを
  確定できても、期限切れの state は送らない。
* **ブロッキング I/O と停止**: ストアの I/O と flush は `spawn_blocking` で行い、
  HTTP と projector のタスクを塞がない。停止時は SQLite の close と並行してミラーを
  止め、ロック待ちは 25 ms 間隔で放棄し、rename 前のチェックポイントは開始・継続しない
  （rename 済みなら flush まで進める）。ミラーの終了待ちは処理中の I/O があるときだけ
  意味を持ち、最大 3 秒（`MIRROR_DRAIN_BUDGET`）。これは SQLite close の 25 秒
  （`CLOSE_TIMEOUT`）の内側で並行に待つため、SCM の待機ヒント（25 + 3 秒）と
  `scripts/deploy/backend.ps1` の 30 秒の待機に収まり、定数は変えない。3 秒を超えた
  flush はバックグラウンドで続き、その結果は次回起動時に再確認する（停止の成功として
  扱わない）。この場合に限り、Stopped の報告後に Tokio ランタイムを
  `shutdown_background` で閉じ、その I/O を待たずにプロセスの終了へ進む（予算内に終わった
  場合と opt-in なしの場合は、従来どおり通常のランタイムの破棄）。取り消せない
  `FlushFileBuffers` の要求が OS 内で完了するまでプロセスの終了処理が残る可能性は
  OS の挙動に依存し、試験していない。
* **`publisher-trust-init`**: Unix と同じく、空のストリームに対する明示的な初期化だけを行う
  （既存値、削除・purge 済みの履歴は初期化条件にならない）。Windows では管理者グループが
  有効なトークン（昇格した管理者、または SYSTEM）が必要で、そうでなければ broker 接続や
  ストア I/O の前に「昇格した管理者プロンプトで実行する」旨のエラーで終わる。
* **運用上の制約**: Backend サービスは SYSTEM（または昇格した管理者）で動かす。非昇格では
  ロックとボリュームを開けず、スナップショットが毎回ストレージ障害になる。稼働中は
  ストアと祖先のディレクトリを移動・削除できない。

## 管理者の入力とミラー

1. root 秘密鍵をオフラインに置き、publisher 鍵・command 署名鍵と分ける。管理者が期待する root fingerprint を確認し、NATS・成果物・command 配送とは独立した認証済み管理経路から、Backend と対象 Agent に `trust-store-provision` で pin する。初回は既存 `root.json` / `state.json` を同じ保護ディレクトリで使うが、同期経路は root を読み取るだけで、作成・置換・削除しない。これは更新経路の分離であり、OS 上の書込権限の物理分離ではない。別配置と移行は後続。
2. 管理者は既存 `trust-state-sign` と `trust-store-apply` で、明示指定した Backend の配送専用ストアへ state を適用する。署名付き artifact API の `KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR` とストアを共用しない。同じ署名済み state を使う場合も別々の保護ディレクトリに適用し、pin・レコード・ロックを共用しない。API 側にもパスが設定されている場合、ミラーは配送用ストアを書き込む前に、検査して開いた両ディレクトリの実体を Unix の device / inode で照合する。同じパスや別名が同じ実体を指す場合、または分離を確認できない場合は配送だけ停止する。ストアを開き直した際も確認し、既存 API の設定・起動・認可は変更しない。カナリアを含む初回対象には、期待する trust set の有効な基準 state も独立経路で事前適用し、root ID / trust set / sequence / digest を記録する。root だけでは未期限切れの古い正規署名を初回取得時に見分けられないため、このスライスの同期は基準 state のないストアに初期投入しない。欠落・破損は管理者が復旧する。
3. ミラーは `PublisherTrustStore` に検証済みの公開スナップショットを切り出す操作を追加する。CLI と同じ `write.lock` 内で pin と state を再読込・再検証し、下記の時計チェックポイントを更新したうえで、対象レコードの耐久性を確認する。公開候補のファイルと親ディレクトリを同じロック内で fsync する（今回の原子的チェックポイント保存で同期済みなら重ねない）。CLI の rename 後のディレクトリ fsync エラーで見えている値は、ここで同期に成功して初めて候補にできる。同期失敗時は候補を返さず broker に送らない。再起動直後と各 CAS の直前も同じ操作を経る。ロックは通信中保持しないため、後続の CLI 更新と CAS は単一トランザクションではない。
   * 単一の長寿命ストアで既存の wall/monotonic 比較と永続 high-water の検査を使う。broker 切断中もローカルの周期検査は止めない。通常は既存 `authorize` と同じ 1 時間間隔で high-water を進め、信頼できる時計で当該 state の期限到達を初めて観測したら、間隔を待たず観測時刻を保存してから期限切れを報告する。どちらも配送専用の `write.lock` と `state.json` の原子的置換を使い、署名済み bytes・sequence は変えない。artifact API 用ストアの high-water には触れない。チェックポイントの保存が失敗した周期は公開せず、障害を報告する。
   * 送信可否は再起動後も永続 high-water を読み直して判定する。許容幅を超える後退は時計不確実、許容幅内でも `max(検査済み wall, 永続 high-water) >= not_after` の候補は配送しない。期限到達の耐久記録が残れば壁時計を戻しても同じ state を再公開しない。保存に失敗して電源断で失われた観測や、停止中の時計経過は復元できない。既存の `apply` / `authorize` の判定は変更しない。
   * 未設定、未対応 OS、欠落、破損、時計不確実、期限切れなら公開しない。署名・時刻検査・後継判定の共有ロジックを再利用する。公開するのは保存された正規の署名付き state bytes のみ（再署名せず、`root.json` やローカルの保存用 envelope/high-water は送らない）。既存 `apply` が末尾 LF の有無を正規化するので、CLI 入力のバイト列の完全保全は約束しない。比較と観測に使う digest は既存 `VerifiedTrustState::digest_hex` と同じ正規 bytes の SHA-256。成果物 manifest 原文の readback 契約とは別である。
4. Backend は正確な `current` の値と revision を読み、同じ pin で署名を再検証し、既存の `check_successor` を共有して比較する。比較元は期限切れでも有効な署名なら sequence・発行時刻・累積失効の下限として残す。候補は送信前に健全なソースから再取得する。正規内容一致なら書かず、降格・同 sequence 競合・別 trust set・失効取消しは拒否。更新は `$KV.publisher_trust.current` に観測した revision を期待 subject sequence とする CAS（例: `update`）。CAS 競合・応答喪失では、現行値の再取得・検証からやり直す。応答喪失後に同じ内容が確認できれば「現行値一致」とし、どの送信が勝ったかは主張しない。別の有効な値が勝ったら、新しい比較元に対して再判定する。結果不明のまま成功・無条件書込に進まない。
5. 初回投入の revision 0 は、管理者が初期化を明示し、構成適合・書込履歴のない空のストリームと有効なローカル基準 state を確認したときだけ許す。通常のミラーでは、bucket/key 欠落、tombstone、取得失敗、署名不正・構成不一致を別々に報告して停止または再読込し、いずれからも自動初期化しない。tombstone に対して再作成する KV `create` の挙動には依存しない。削除・broker 再作成後は自動復旧を止め、管理者が退避した署名済み state と対象ホストの sequence/digest を照合してから再投入を判断する。broker の revision は書き込み競合の検出にしか使わない。

稼働中のミラーは、最初に適合を確認したストリームの作成時刻を、照合エラーや
再接続をまたいで保持する。通常更新・明示初期化とも、初回スナップショット取得後に
broker の構成と作成時刻を再確認し、その応答を受けてから耐久スナップショットを
取り直す。同名の別ストリーム、候補や pin の変更、期限切れ、または同期失敗を
検出した回は書き込まない。最終スナップショットから CAS 送信開始までに追加の
broker 照会はない。この照合記録はプロセス内に限られる。JetStream は作成時刻を
CAS の条件にはできないため、事前確認と CAS は不可分ではない。ミラーを停止し、
送信済み CAS の処理が終わるまで待ってからストリームを交換する。旧 `current` と
復旧値を照合してからミラーを再起動する。

## Agent 同期、保存、復旧

取得またはローカル確定中の再接続通知は次の一巡にまとめる。処理は重ねず、
完了後に再接続ジッターを経て通常周期や再試行の待ち時間を短縮する。停止要求を
優先し、既に開始したローカル確定が終わるまで待つ。

### broker 側の明示 opt-in

正本は `configs/nats-server.users.conf` の Agent publish allow にある二行。
配備スクリプトだけが配備時にその二行のコメントを外す。既定は無効。
有効・無効の決定順は明示指定、配備先の管理者用記録、既定値の順で、稼働中の
設定から承認を推測しない。旧手順で二行のいずれかを有効にしたまま記録がない
場合は上書きを拒否する。内容を確認し、明示的に有効化または無効化する。

| 操作 | Linux バンドル（OCI を含む） | Windows フォルダ配備 |
| --- | --- | --- |
| 有効化 | users モードで `KANADE_NATS_PUBLISHER_TRUST_SYNC=enabled` を付けて `setup.sh` | `deploy-nats.ps1 -UseNatsUsers -PublisherTrustSync enabled` |
| 維持 | `KANADE_NATS_PUBLISHER_TRUST_SYNC` を指定せず再配備 | 通常のバイナリ更新は設定を保持。`-UseNatsUsers` で再生成する場合も `-PublisherTrustSync` を省略すれば記録を再利用 |
| 無効化 | `KANADE_NATS_PUBLISHER_TRUST_SYNC=disabled` を付けて `setup.sh` | `deploy-nats.ps1 -UseNatsUsers -PublisherTrustSync disabled` |
| 有効な状態から token モードへ変更 | `KANADE_NATS_AUTH_MODE=token` と `KANADE_NATS_PUBLISHER_TRUST_SYNC=disabled` を同じ実行で指定 | `-UseNatsToken -PublisherTrustSync disabled -NatsToken <token>` を同じ実行で指定 |

Linux は `/etc/kanade/nats-publisher-trust-sync`（root 所有、`0600`）、
Windows は 64-bit `HKLM\SOFTWARE\Kanade\Nats` の `PublisherTrustSync` に
明示設定を記録する。無効化を記録するので、後で users モードに戻しても
権限は復活しない。Linux、Windows ともに入力の検証後、broker の設定を
置き換える前に無効化を記録する。配備に失敗した場合、記録は無効のままだが、
稼働中の broker では旧設定が残り得る。配備をやり直し、権限が取り消されたことを
確認する。
既存の users 資格情報を配備する手順と Windows 再生成時のハッシュ指定は従来どおり。
Linux では稼働中の broker を自動再起動しないため、
設定を反映するには管理者が `sudo systemctl restart nats-server` を実行する。
Linux SSH 一括配備は記録を維持するだけで、切替入力は転送しない。
Windows の Agent 経由 NATS 更新はバイナリ専用で、切替には使わない。
有効な状態で認証方式未指定の Windows `-ForceConfig` は拒否する。
手書きの broker 設定やデモ配備はこの opt-in の対象外。

この操作は breakglass、token モード、subscribe、trust store を変更しない。
broker 側の許可と別に、対象の `agent.toml` で明示的に有効化する。

```toml
[publisher_trust_sync]
enabled = true
store_dir = '/var/lib/kanade/publisher-trust-delivery'
# Windows: store_dir = 'C:\ProgramData\Kanade\publisher-trust-delivery'
```

`store_dir` は対象 Agent に管理者があらかじめ用意した絶対パス。祖先に symlink を
含むパスは拒否するので、macOS では `/var/...` ではなく `/private/var/...` で書く。Windows では
ドライブ文字付きの絶対パスに限り、`\trust` や `C:trust` のようなルート相対・
ドライブ相対の指定は起動時に `absolute_path_required` で拒否する。UNC など
固定ローカル NTFS 以外は、ストアの検査が `invalid_store` で拒否する。Windows の
既定先 `Kanade\publisher-trust-delivery` を使う場合も、明示的に指定する。
`[agent].nats_url` には資格情報を含めず、専用接続には `KANADE_NATS_USER=agent`
と `KANADE_NATS_PASSWORD` を用いる。共有 token しかない場合も通常接続の
認証選択は変わらないが、配送には使わない。通常接続 `kanade-agent/<pc_id>`
と補助接続 `kanade-agent` を区別し、後者を特定ホストの認証証拠としない。
同期を停止するには `enabled = false` として Agent を再起動する。pin と
最後に確定した state は残る。

* ローカル設定の opt-in とストア指定を起点に、専用ワーカーを一つ立てる。書込可能なプラットフォーム・pin・基準 state の確認を取得より先に行い、未設定なら保存先も作成しない。この基準の有無は保護ストアのロック内でも確認し、確認後の消失を `apply` の初回投入に変えない。基準は期限を過ぎても署名が有効なら更新比較に使うため、オフライン中に期限切れとなったホストも有効な後継で復帰できる。正常時は起動・再接続時と周期（初期値 30 秒 ± 5 秒）に取得する。NATS 接続 callback からは起床通知だけを送り、取得は全体 5 秒で打ち切る。失敗時はジッター付きで再試行間隔を伸ばす（上限 60 秒、再接続で解除）。取得・ローカル確定は一度に一件、同期 I/O は通信タスクを塞がず、キャンセル後に重複した書込みを始めない。Backend ミラーも起動・再接続時と同じ有界周期で再照合する。
* broker の応答は `current` の PUT だけを候補とし、サイズ上限を検証前に確認する。署名、trust set、sequence、発行時刻、累積失効、時計と `not_after` は既存の `apply` 規則で扱う。既存 `Unchanged` は時刻検査前の同一判定なので、別にローカル健全性を確認する。再受信・再接続・broker timestamp で有効期限や high-water を延ばさない。欠落・削除・通信失敗・不正候補でローカル確定値を消さない。
* **Linux / macOS**: 管理 CLI と同じ `PublisherTrustStore` と `write.lock` (`flock`) を使い、競合時はロック内で現在値を再検証する。既存の所有者・祖先・mode・通常ファイル・リンク数・no-follow 検査（macOS の extended ACL 検査を含む）を緩めない。署名済み state（sequence を含む）と high-water を単一 `state.json` にし、同一ディレクトリの private temp を fsync → 原子的 rename → ディレクトリ fsync。rename 後の同期失敗は未確定として報告し、見えている新値を旧版で上書きしない。次回同値やプロセス再起動時も、耐久性が確認できるまでは read-back だけで成功にせず、ロック内で検証・必要なディレクトリ同期を行う。確認済み同値の再取得では state を再書込しない。
* **Windows Agent**: Linux/macOS と同じワーカー（`publisher_trust_sync`）、同じ `[publisher_trust_sync]` 設定、同じ Agent ロール資格情報と完全一致の `current` direct GET、周期、5 秒の通信予算、backoff、期限規則を使う。共有 token への fallback も、broker の新しい権限もない。ストアは [Windows のローカル管理ストア](#windows-のローカル管理ストア) を `--dir` と同じ検査で開く。Agent は root pin とストアを作成・修復・置換せず、管理者が用意した pin と基準 state を要求する。欠落は `no_pin` / `no_baseline`、所有者・DACL・reparse point・リンク・祖先の不適合、`write.lock` の欠落・不適合、固定ローカル NTFS 以外、installer ストアや `KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR` との重なりは `invalid_store` で、同期だけを止め、補助接続も書込も行わない。分離はストアを開く前とロック取得後の両方で確認する。確定は `apply_synchronized` で行い、ボリューム flush の後、同じロック内で記録を開き直して再検証できた場合にだけ `durable_advanced` / `durable_unchanged` を記録する（読み戻せなければ `storage_unconfirmed`）。broker 不達、Agent 再起動、候補の拒否では最後に確定した state を保持する。
  * **ボリューム flush の頻度**: flush はボリューム全体に及ぶため、同じストアのインスタンスが同じ NTFS ファイル ID・同じ検証済みレコードを flush 済みなら、同値の再取得では flush しない。flush が起きるのは、プロセス起動後に初めて確認するとき、後継の rename 後、期限・high-water のチェックポイント保存後、CLI など別の書き手が記録を置き換えたとき（ファイル ID が変わる）だけ。flush の失敗・rename 後の結果不明では確認済みの記録を破棄し、次回に再確認する。rename 前に失敗した置換（共有違反の予算切れ、停止）は、同じファイルが残っていることを確認できた場合に限り確認済みの記録を保つ。確定行の `volume_flushes` はそのストアの累計で、Unix の行には出ない。昇格した Windows Integration の Agent 試験はこの回数を固定する。初回確定で 1、後続の同値ポーリングでは増えず、後継と失効で各 1、CLI の置換後の初回確認で 1、再起動後の初回確認で 1。通常運用の 30 秒周期のポーリングでは flush しない。ファイル ID を保ったままの上書きは管理者の権限で可能だが、この確認の対象外。
  * **停止**: SCM の停止要求は Agent 自身が受け取り、ワーカーに停止を通知して終了を待ってから戻る（Unix の SIGTERM と同じ）。ワーカーは新しい周期・新しいローカル処理を始めない。ロック待ちは 25 ms 間隔で停止を確認して放棄し、rename 前のコミット（共有違反による置換の再試行中を含む）と、未確認の同値記録に対する新たなボリューム flush は開始・継続しない（いずれも記録を書かず、staging ファイルを消す）。周期を停止で終えたワーカーは `result="stopped"` を記録する（Windows のみ。Unix のログは変えない）。rename 済みのコミットは flush まで進める。ワーカーの終了待ちは、停止要求から 5 秒の既存予算のうち最大 3 秒に収め、残り（2 秒以上）をランタイムの停止に充てる。終了を待つのは Agent が最終待機に入ってワーカーの結合を宣言した後だけで、同期が無効な Agent や、起動途中（最終待機の前）に届いた停止では、従来どおり Agent の処理を直ちに取り消し、ランタイムの停止に 5 秒をすべて充てる。予算を超えて打ち切られた場合も、見えるのは旧または新の完全な一レコードで、次回起動時に未確認として再確認する。コンソール実行で NATS 接続が失われた終了経路では、Unix と同じくワーカーの終了を待つ。
  * **運用上の制約**: 同期は SYSTEM で動くサービスを前提とする。非昇格のコンソール実行ではロックとボリュームを開けず、取得後に毎回 `storage_unconfirmed` となる。Agent はストアと祖先のハンドルを削除共有なしで保持するため、稼働中はそれらのディレクトリを移動・削除できない。
  * **未実装・未試験**: Windows の配送カナリア（Gate 3/4 相当、publisher rotation と root 交代を含む）、Agent の admission と package 取得、typed dispatch、capability 広告、`deploy apply`、fleet スクリプト、本番ホスト・鍵・broker。電源断、実配備ホスト、固定ローカル NTFS 以外のボリュームは試験していない。
* 切断中やオフライン再起動後も前回確定値を保持し、利用時は既存ストアから再検証する。欠落・期限切れ・時計不確実・破損では既存の**新規 package 認可**のみ fail closed。既存 Agent の起動・接続・通常ジョブは継続し、このスライスでは常駐の認可呼び出しを増やさない。既存 high-water の更新は既存ストア操作の責務のまま。管理者によるローカルストア全体の巻戻しは対象外。
* publisher rotation は新旧鍵を重ねた state を配り、対象ホストの確定 sequence/digest と健全性を確認してから、旧鍵を恒久失効させた後継を配る。未接続のホストに即時失効は保証できない（そのホストの確定済み state と既存の期限が効く）。

### root 交代時の管理切替

root rotation/侵害対応は自動配送外の管理作業。古い `current` を残したまま pin を替えると署名検証で停止し、キーの削除だけでは revision 0 の初期化条件を満たさない。切替は次の順序で行い、途中で確認できなければ配送停止を維持する。

1. Agent 同期と旧ミラーをすべて停止し、旧 writer からの新規書込を遮断する。送信済み CAS は確定・拒否を照合するか、broker 側で処理を終え、遅延送信が新ストリームに届かないことを確認する。停止要求や ACK timeout だけを完了とみなさない。書込停止後に旧 `current` と各ストアを退避し、照合できた trust set、最大 sequence / `issued_at`、digest、累積失効の和集合を独立した管理記録に残す。
2. 同じ trust set、観測済み最大値より大きな sequence、後退しない `issued_at`、全観測済み失効を含む基準 state を新 root で署名する。認証済み独立経路で Backend と対象 Agent に新 root を pin した保護ストアを準備し、基準 state を耐久確定して一致を確認する。旧 pin は配送で置換しない。確認できないホストは対象外とし、独立経路で再登録するまで同期を再開させない。
3. broker 管理者は旧ストリームを退役させ、同名・同じ完全一致 ACL で、書込履歴のない適合ストリームを新設する。明示的な初期化でだけ新 root の基準を revision 0 CAS で投入し、読戻しで root ID / trust set / sequence / digest がローカルの基準と一致することを確認する。初期化を解除して通常のミラーと準備済み Agent を再開し、新 root の後継が非ゼロ revision の CAS で公開され、Agent に耐久確定することを拡大前に確認する。失敗しても旧 root に戻したり、古い state や失効済み鍵を復活させたりしない。

## 受入マトリクスと段階ゲート

配備 ACL の回帰は、本番環境ではなく使い捨ての設定で検証する。
Linux は `bash deploy/test-nats-auth-mode.sh <fixture-dir>`、Windows は
`pwsh -File scripts/deploy/nats-users.Tests.ps1 -AclFixtures <fixture-dir>` で、
既存の空ディレクトリに既定・有効化・再配備・無効化の描画結果を保存する。
それぞれのディレクトリの絶対パスを `KANADE_TEST_PUBLISHER_TRUST_ACL_FIXTURES` に指定し、
`PATH` に NATS 2.14.3 を置いて
`cargo test --locked -p kanade-agent --test nats_role_conformance publisher_trust_acl_is_an_exact_two_grant_opt_in -- --ignored`
を実行する。二つの完全一致 read の成功と、他の操作の broker 側権限拒否を照合する。

以下は**合格条件**であり、マトリクス全体の試験結果ではない。観測はローカルの構造化ログと既存 CLI から行う。root ID、trust set、sequence、正規 digest、`not_after`、結果分類を出すが、payload、資格情報、秘密鍵は出さない。heartbeat/wire 変更なし。Backend の公開確認・Agent の取得・Agent の耐久確定（更新または同値）を区別する。

Unix Backend の集中試験は CI とローカル E2E の対象。固定版 `nats-server` を
`PATH` に置き、`python3 scripts/ci/magi-e2e.py --publisher-trust-mirror` でこの範囲だけを検証できる。

Agent 同期の集中検証で実行した範囲（WSL Linux、broker 試験は使い捨ての NATS 2.14.3）:

| 対象 | 実行したコマンド | 合格件数 |
| --- | --- | ---: |
| 起動条件・同期・Backend 不在の再接続 | `cargo test --locked -p kanade-agent --bin kanade-agent publisher_trust_sync -- --include-ignored` | 5 |
| users ACL の許可・拒否と token の分離 | `cargo test --locked -p kanade-agent --test nats_role_conformance publisher_trust_ -- --ignored` | 2 |
| 署名ストアと設定の回帰 | `cargo test --locked -p kanade-shared --lib -- publisher_trust::tests:: config::tests::` | 72 |
| ミラーの回帰、通常・補助接続の監査とホスト帰属 | `cargo test --locked -p kanade-backend --bin kanade-backend -- publisher_trust_mirror::broker::tests:: publisher_trust_dedicated_user_preserves_backend_auth_audit --ignored` | 13 |

Windows の起動条件は `cargo test --locked -p kanade-agent --bin kanade-agent publisher_trust_sync_startup_tests`
で確認する。無効・未設定・不正設定・相対パス・ルート相対／ドライブ相対の指定では
同期対象にならず、ストアに触れないことを全 OS 共通の純粋関数で検証する。
既存の実 Agent 試験 `disabled_or_unsupported_leaves_only_the_primary_connection`
は、全 OS で `enabled = false` の対照として通常接続だけが残ることを確認する。
Windows の有効時の範囲（昇格した Windows Integration、実ローカル NTFS、NATS 2.14.3 の
users モードと Agent の完全一致 grant）:

| 試験 | 範囲 |
| --- | --- |
| `publisher_trust_agent::windows::agent_synchronizes_the_protected_ntfs_store` | ストア・pin の欠落と基準 state の欠落（補助接続なし・作成なし）、初回同期、切断と再接続、同値、後継、失効、改ざん・別 root・下位 sequence・失効の欠落・過大値の拒否、稼働中の基準 state と pin の欠落、DACL と所有者の不適合、`write.lock` の欠落と DACL 不適合（補助接続なし・再作成も修復もなし）、ロック待ち中の ping 応答と CLI の同時適用、切断中の再起動、各段階の `volume_flushes` |
| `publisher_trust_agent::windows::scm_stop_during_a_commit_keeps_one_complete_record` | 一時サービス（LocalSystem）として起動した Agent の同期。削除共有なしで `state.json` を開いた読み手が置換を妨げる間に後継を取得させ、staging ファイルの存在を外から確認してから実 SCM 停止。5 秒以内に Stopped となりプロセスが終わること、後継を取得した周期が `result="stopped"` で終わること（ワーカーが結合されず打ち切られた場合はこの行が残らない）、それ以前に置換の予算切れがないこと、旧レコードが検証でき staging ファイルが残らないこと、読み手を閉じて再起動した後に後継が確定すること |
| `publisher_trust_agent::windows::scm_stop_with_an_unreachable_broker_is_prompt_and_clean` | 同期を有効にした一時サービスを到達不能な broker で起動し、起動ログの直後に実 SCM 停止。3 秒未満で Stopped、終了コード 0、基準 state が変わらないこと |
| `publisher_trust_agent::windows::scm_stop_with_sync_disabled_is_prompt_and_clean` | 同期を無効にした一時サービスを接続・購読まで進めてから、Stop を連続 2 回送る。3 秒未満で Stopped、終了コード 0、同期ログが出ずストアも作られないこと |
| `publisher_trust::windows_store::tests::confirmed_unchanged_records_are_not_flushed_again` | 同値の再確認で flush しないこと、rename 前に失敗した置換の後も flush しないこと、新しいインスタンスと別の書き手の置換で一度だけ flush すること |
| `publisher_trust::windows_store::tests::stopped_writer_abandons_the_lock_wait_and_does_not_start_a_commit` | 停止によるロック待ちの放棄と、ロック取得後・staging 後 rename 前・未確認の同値 flush 前に停止した場合にコミットも flush も始めないこと |
| `publisher_trust::windows_store::tests::synchronization_refuses_a_missing_or_unsafe_lock_without_repair` | `write.lock` の欠落と DACL 不適合を取得前の確認で拒否し、再作成も修復もしないこと |

実 SCM 停止の試験は、staging 後・rename 前の置換再試行中に止める。rename 後のボリューム
flush の途中は外から保持できないため実 SCM 停止では試験しておらず、rename の前後で
プロセスを強制終了した場合の読み戻しを #1824 の `process_termination_before_and_after_rename_leaves_complete_records`
が扱うだけである。これらの Windows 試験は昇格が必要なため、この変更の作成環境（非昇格）では
実行していない。

観測記録: [Windows Integration](https://github.com/kanadehq/kanade/actions/runs/52887335461/job/163740667185)
（コミット `07f7daad`）で `magi-e2e.py --windows-publisher-trust` の三 harness が
いずれも 0 ignored で合格した。ストア試験 10 件、`kanade` CLI の準備を挟んで Agent 試験 2 件
（上表の二件、計 421 秒）である。この実行で観測した `volume_flushes` は、試験の断言が
固定する値と一致した。初回確定で 1、切断・再接続後を含む同値ポーリングでは増えず、後継と
失効でそれぞれ 1 増え（計 3）、拒否された候補・基準 state と pin の一時欠落・DACL と所有者の
不適合・`write.lock` の拒否では増えなかった。CLI との同時適用では、Agent が先に後継を
確定した場合だけ 1 増え、CLI が置き換えたファイルの初回確認で 1 増える（計 4 または 5。
どちらの経路だったかは合格時に出力されないため記録していない）。切断中の再起動後は、
新プロセスの初回確認で 1、その後の同値確認でも 1 のままだった。つまり flush は
耐久置換と、プロセス起動後または別の書き手による置換後の初回確認でだけ起き、同値の
ポーリングでは起きない。

停止経路を変更した後のコミット `49894cf8` の
[Windows Integration](https://github.com/kanadehq/kanade/actions/runs/52903219498/job/163782959130)
では、Agent の harness を `--include-ignored` で実行し、必須 4 ケース（上表の Agent 試験 4 件。
到達不能な broker での停止と、同期無効での停止を含む）と非昇格の 1 件が名前で `ok` となった
（5 passed、0 ignored、計 412 秒）。各停止の所要時間は合格時に出力されないため記録していない。
停止の 2 件の合格は、3 秒未満という断言を満たしたことだけを示す。SCM の Shutdown 制御と、`run_agent`
開始前に届く停止は `sc` から再現できないため試験していない。

それ以前の実行（[コミット `469e2f0e`](https://github.com/kanadehq/kanade/actions/runs/52871888732/job/163686313404)）では
Agent の二試験とも失敗した。試験設定の `keep_days = 1` により Agent の起動ごとにその日の
ログファイルが削除され、ログ位置がずれたためである（`07f7daad` で修正）。

サービスがワーカーの終了を待たない実装でこの SCM 試験が失敗することは、`result="stopped"`
の行が結合されたワーカーからしか出ないという構造で担保しており、その実装に戻した
変更を CI で実行して確かめてはいない。

既存の CI 適合試験にも実 Agent プロセスでの検証を追加した。使い捨ての NATS
2.14.3 を使い、`cargo test --locked -p kanade-agent --test nats_role_conformance publisher_trust -- --ignored`
は Windows で 2 件、WSL Linux（`--target x86_64-unknown-linux-gnu`）で 4 件合格した。
`/connz` で、Linux の無効時と Windows の有効設定時には通常接続だけが残ることを確認した。
Linux では未準備で起動し、確定後に pin の破損と基準 state の欠落を順に作って接続を切断した。
各異常時に新しい補助接続を開かず、復旧後は Backend 不在でも新しい補助接続で後継を
確定し、Agent と broker の停止後にストアを開き直して読み戻せた。macOS の試験は
CI の対象だが、この集中検証では実行していない。これらは本番環境や実機カナリアの結果ではない。

| ゲート | 試験境界 | 合格条件 |
| --- | --- | --- |
| 1: 無効時の互換性 | 起動 fixture：未設定、旧 Agent、Windows、users 認証拒否・共有 token のみ、pin または基準 state なし。 | 無効時は bucket 作成・新規配送接続・ファイル変更なし。未対応/未準備 Agent は GET も作成もなし。既存設定・起動・通常ジョブ、#1780/#1783 の API 契約は不変。 |
| 1: 署名付き公開との分離 | 配送用と API 用の別ストアに同じ state を適用し、high-water は期限 30 分前とする。upload なしでミラーだけが期限到達を記録した後、壁時計を 10 分戻して Backend を再起動し、他の条件を満たす署名付き upload を行う。配送無効を対照にし、同じ実体を直指定・別名指定した場合も試す。 | ミラーは期限到達を記録した旧 state の公開を拒否する。API 用 high-water は upload 前まで不変で、upload は配送無効時と同じく成功する。ストアが同一実体か分離を確認できない構成ではミラーだけが停止し、API 用レコードに書き込まない。 |
| 2: broker 権限 | `nats_role_conformance` で既存 users 設定の opt-in 差分、固定版 broker（ベースは 2.14.3）と実 `async-nats`（0.50）を使用。 | Agent の STREAM.INFO と完全一致 GET が成功し、別キー、本文で key/revision を指定する読み取り、watch/consumer 作成、生 KV subscribe、PUT/delete/purge、stream 管理と breakglass は拒否。Backend のみの通常書込経路を確認。broker の権限拒否を確認し、単なる timeout やテスト 0 件を合格にしない。 |
| 2: ミラー整合性 | 実 broker と障害注入：初回 CAS、並行 winner、適用直前/送信直後の切断、ACK 喪失、現行期限切れ、不正署名、欠落と tombstone、サイズ／構成違反。 | 同値なら revision 不変。競合後は検証済み現行値からだけ更新し、降格・取り消しなし。応答不明時は再読込、無断再初期化なし。期限切れの正規現行値でも下限を保持。不健全なソースからは公開せず、既存値を消さない。 |
| 2: ミラーの公開前耐久性 | CLI が sequence 2 を rename した直後の dir fsync を失敗させる。2 が読み取れるままミラー側の同期も失敗させ、異常停止で 1 に戻る場合と、再同期で 2 を耐久確定できる場合を試す。 | 同期に成功するまでは KV と Agent は 1 のまま。1 に戻った再起動でも KV/Agent が先行しない。再同期で確定できた場合だけ 2 を公開し、直後の再起動でも Backend に 2 が残る。 |
| 2: ミラーの時計 | broker 切断中、通常チェックポイントの間隔未満で期限を越える。期限を観測した後、元の high-water より後だが期限前に壁時計を戻して再起動し、broker を復旧する。許容幅の内外とチェックポイント保存失敗も注入する。 | 期限観測は broker なしで即時に耐久記録される。後退が許容幅外なら時計不確実、許容幅内でも期限切れとして旧 state を公開しない。保存失敗時はその周期の送信なし。時計復旧後に、有効な後継で公開を再開できる。 |
| 3: Unix カナリア | Linux/macOS の実 filesystem と実 broker。基準を事前適用し、次の sequence の公開、Backend 停止中の取得、Agent 再接続を観測。 | 正常接続済みなら公開確認時点から、切断していたホストは公開済みの値への再接続時点から、それぞれ 120 秒以内に durable read-back まで成功。root ID / trust set / sequence / digest 一致。繰り返し GET は無書込。不正署名・別 root/set・旧 sequence・同 sequence 異内容・未来・期限切れ・過大の候補で確定値不変。 |
| 4: 保存・オフライン | CLI と同期を並行実行。temp 書込・fsync・rename 前後・dir sync 失敗と再起動、切断、時計後退、破損／権限不備を注入。 | 確定したファイルは旧か新の完全な一件。成功報告済みの書込は再起動で保持。未確定の同値を検証なしに成功にしない。後から適用した CLI state を上書きしない。オフラインでも既存処理は継続し、既存の package 認可は期限・時計・破損で拒否。 |
| 4: rotation と失効 | 新旧鍵の重複 → 確定確認 → 旧鍵失効 → 再接続・再起動。失効取消し候補を投入。 | 既存のローカル認可 fixture で重複期間・失効後の拒否を確認し、累積失効を保持。オフラインの未反映を成功に数えず、heartbeat 一回分を保証にしない。root pin と typed の状態は不変。 |
| 4: root 交代 | 旧 CAS を実 broker で確定させ、応答喪失中に管理切替を試みる。旧 writer 遮断・独立読み戻し後、残存 `current` とキー削除のみを負例として試す。新 pin と基準を準備した A/B と旧 pin の C を使う。 | CAS 未解決なら切替不可。旧値残存・キー削除だけでは配送は進まず、新ストリームへの明示初期化と、その後の通常 CAS を起点とする共通の 120 秒以内に A/B の耐久確定を確認する。C は未切替。A/B のオフライン再起動後も観測済み下限と累積失効を維持し、旧 root 署名・下位 sequence・失効欠落を拒否する。 |
| Windows Agent | 昇格した実ローカル NTFS と実 broker で、上記 Windows Agent 試験。 | Agent の読み取り専用同期だけを有効化。保存境界・CLI・Agent 同期の各 harness が 0 件や ignored を含まずに合格すること。Unix 合格を代用しない。 |
| Windows Backend | 昇格した実ローカル NTFS、NATS 2.14.3 の users モード、実 Backend・実 Agent・実 CLI・実 SCM で、[Windows Backend の試験](#windows-backend-の試験)。 | 既定無効の Backend は接続もストア I/O もしない。管理者が適用した署名付き state を実 Backend がミラーし、実 Windows Agent が 120 秒以内に耐久確定する（Agent 切断後と Backend 停止中を含む）。Backend ミラーと Agent の各 harness が 0 件・ignored・名前の欠落を含まずに合格すること。Unix 合格を代用しない。Windows の配送カナリアは後続。 |

### Windows ローカル保存の受入記録

| 対象 | 確認結果（`0225e625`） |
| --- | --- |
| 固定ローカル NTFS の保存境界と管理 CLI | [Windows Integration](https://github.com/kanadehq/kanade/actions/runs/52760431434/job/163326232055) で保存境界 10 件、CLI 4 件が合格、両方とも ignored 0 件。昇格が必要な保護・競合・プロセス終了前後の読み戻しを含む。 |
| Unix の共有 trust・認可と管理 CLI | [Linux CI](https://github.com/kanadehq/kanade/actions/runs/52760431528/job/163299497895) と [macOS CI](https://github.com/kanadehq/kanade/actions/runs/52760431528/job/163299498202) が合格。両方で `publisher_trust::tests`、`package_admission::tests` と CLI の `provision_apply_status_and_rollback_refusal` の成功を確認。 |
| Windows の隔離 installer ストア | [Windows CI](https://github.com/kanadehq/kanade/actions/runs/52760431528/job/163299498127) で `trust_pin_revocation_and_anti_rollback_survive_reopen` が合格。 |

この記録は対象コミットの試験結果であり、後続コミットの合格を意味しない。
電源断、固定ローカル NTFS 以外の実ボリュームは未試験。Windows の Backend 配送は下記の
[Windows Backend の試験](#windows-backend-の試験)で扱い、この表の対象外。
Windows Agent 同期の受入記録は、この表の後続コミットの Windows Integration で確認する。
プロセス強制終了の結果を電源断耐久性の証拠には使わない。

### Windows Backend の試験

`magi-e2e.py --windows-publisher-trust` が昇格した Windows Integration で実行する
（実ローカル NTFS、NATS 2.14.3 の users モード、試験専用の鍵、`%ProgramData%` 配下の
使い捨てストア）。システム時計は変えず、時計の場合分けは注入した時計で行う。
いずれのケースも名前で `ok` を照合する（0 件、ignored、名前の欠落は失敗）。

| 試験 | 範囲 |
| --- | --- |
| `publisher_trust_mirror::windows::disabled_mirror_starts_nothing_and_touches_no_store` | 未設定・`enabled = false`・不正な設定でワーカーが起動せず、ストアを作らず、broker に接続しないこと（昇格不要） |
| `publisher_trust_mirror::windows::init_refuses_without_elevation_before_any_io` | 非昇格の `publisher-trust-init` が接続もストア作成もせずに昇格を求めるエラーで終わること。昇格したプロセスでは何もしない（GitHub の Windows ランナーは昇格しているため、CI ではこの分岐を観測しない） |
| `publisher_trust_mirror::windows::explicit_initialization_needs_a_pristine_stream` | 空のストリームへの明示初期化（revision 1 がストアの正規 bytes と一致）、既存値・削除済み履歴・purge 済みストリームの拒否、ローカル記録の不変 |
| `publisher_trust_mirror::windows::successor_unchanged_and_revocation_flush_only_new_records` | 後継と失効の CAS による前進、同値の周期で `current` を書き換えず flush も増えないこと（flush 数は新しい記録の数と一致） |
| `publisher_trust_mirror::windows::expiry_while_running_or_stopped_and_clock_rollback_are_never_published` | 稼働中・停止中の期限到達のチェックポイント（broker への書込なし）、許容幅外の時計後退（時計不確実）と許容幅内（期限切れ）、その後の有効な後継の公開 |
| `publisher_trust_mirror::windows::lost_ack_is_confirmed_by_reading_back_current` | ACK を落とすプロキシ越しに、読み戻しで更新を確認し、無条件書込をしないこと |
| `publisher_trust_mirror::windows::broker_disconnect_reconnect_and_backend_restart_keep_the_value` | 切断中に記録と flush 数が変わらず、再接続後に再確認されること、ワーカーの再起動後の初回確認で flush が一度だけ起きること |
| `publisher_trust_mirror::windows::concurrent_cli_apply_wins_and_is_mirrored` | ミラーのロック待ちと CLI の同時適用で、後から適用した CLI の値が公開され、古い値で上書きされないこと |
| `publisher_trust_mirror::windows::missing_or_unsafe_store_lock_and_ancestors_stop_only_the_mirror` | ストアの欠落（作成しない）、`write.lock` の欠落（再作成しない）と DACL 不適合、祖先の DACL 不適合、`state.json` の DACL 不適合で、ストアのファイルも `current` も変わらないこと |
| `publisher_trust_mirror::windows::shared_or_aliased_stores_stop_only_the_mirror` | artifact ストアとの共有（同一、大文字小文字違い、junction、symlink、親、存在しない artifact ディレクトリ）でミラーだけが止まり何も書かないこと。分離した保護ディレクトリでは公開できること |
| `publisher_trust_mirror::windows::stop_is_prompt_when_idle_and_during_a_lock_wait_or_commit` | `BackendResources::close` が待機中は 1 秒未満、ロック待ち中と置換の再試行中（staging あり）は 3.5 秒未満で戻り、staging を残さず旧レコードだけが残ること |
| `publisher_trust::windows_store::tests::publication_snapshot_flushes_only_new_records_and_checkpoints` | 公開元の初回確認で flush 1 回、同値と CAS 前の取り直しで 0 回、CLI 置換・1 時間のチェックポイント・期限到達で各 1 回。時計後退の両ケース |
| `publisher_trust::windows_store::tests::publication_source_refuses_other_operations_and_stops_waiting` | 公開元での apply・同期適用・provision・状態表示の拒否、同期用ストアでの公開拒否、停止によるロック待ちの放棄、`write.lock` を再作成しないこと |
| `publisher_trust::windows_store::tests::publication_source_proves_separation_by_handle_identity` | 同一パス・大文字小文字違い・祖先・存在しない artifact・symlink・8.3 名（ボリュームが短い名前を持つ場合）の拒否と、分離した保護ストアでの成功 |
| `publisher_trust::windows_store::tests::publication_source_is_separate_from_the_installer_area` | ProgramData の代わりの使い捨て保護ディレクトリ（試験専用、実行時の上書きはない）で、installer 領域 `Kanade\deploy` の内側の配送先、installer 領域を含む配送先、内側の配送先の別名（大文字小文字違い、8.3 名）を、名前の検査を経ないハンドル実体の検査単独でも、公開元全体でも拒否し、何も書かないこと。兄弟の配送先では成功すること |
| `publisher_trust_agent::windows::backend_mirror_reaches_the_agent_durably_within_120_seconds` | 実 `publisher-trust-init`、実 Backend、実 Agent、実 CLI。CLI 適用の完了から 120 秒以内に Agent が `durable_advanced` を記録し、Agent の保護ストアを開き直して sequence と digest が Backend ストアと一致すること。Agent を止めて次の sequence を適用し、Backend の確認後に Backend を止めて Agent を再起動すると、再起動から 120 秒以内に同様に耐久確定すること |
| `publisher_trust_agent::windows::backend_scm_stop_when_idle_is_prompt_with_and_without_the_opt_in` | LocalSystem の一時サービスとして Backend を起動し、ミラーの有効・無効それぞれで実 SCM 停止が 30 秒未満、終了コード 0、ストア不変。無効時はミラーのログが一行も出ないこと |
| `publisher_trust_agent::windows::backend_scm_stop_during_a_checkpoint_keeps_one_complete_record` | 期限到達のチェックポイントの置換を削除共有なしの読み手で妨げ、staging を確認してから実 SCM 停止し、その置換が停止で中断されたこと（`stage="commit"` の行）を確認する。30 秒未満で停止し、staging を残さず旧レコードが検証でき、`current` が変わらないこと。再起動後は期限到達を記録し、期限切れの state を公開しないこと |

保存境界の harness も、Backend ミラーと Agent の harness と同じく必須ケース
（`WINDOWS_STORE_TRUST_CASES`）を名前で照合する。`--ignored` で実行するため、`#[ignore]` が
外れたケースも選ばれずに名前の照合で失敗する。

**観測（CI）**: [Windows Integration](https://github.com/kanadehq/kanade/actions/runs/52933370632/job/163881400347)
（`06515f00` と当時の main のマージ、固定版 NATS 2.14.3）で `magi-e2e.py --windows-publisher-trust`
の四 harness がすべて 0 ignored で合格した。

| harness | 合格件数 | 所要時間 |
| --- | ---: | ---: |
| 保存境界（上表の `windows_store` の 13 件。installer 領域の試験はこの実行の後に追加したため含まない） | 13 | 7.36 秒 |
| 管理 CLI | 2 | 4.07 秒 |
| Backend ミラー（上表の `publisher_trust_mirror::windows::` 11 件） | 11 | 9.23 秒 |
| Agent（上表の Backend の 3 件、既存の Agent 試験 4 件、非昇格の 1 件） | 8 | 404.91 秒 |

この実行で観測できたのは、各ケースが断言を満たして合格したことだけである。つまり、
CLI 適用の完了から Agent の耐久確定まで、および Agent の再起動（Backend 停止中）から耐久確定までが
いずれも 120 秒未満、Backend の実 SCM 停止はミラーの有効・無効とも、チェックポイント中も 30 秒未満、
Backend ミラーの flush 数は初回確認で 1、後継で 2、失効で 3、再起動後の初回確認で 1（同値の周期では
増えない）。個々の配送時間と停止時間は、合格したテストの出力を libtest が表示しないため、
この実行では記録されていない。以後の実行では、各試験が `KANADE_TRUST_MEASUREMENTS` に測定値
（配送時間、SCM 停止時間、Agent と Backend の `volume_flushes`）を書き、`magi-e2e.py` が
`MEASUREMENT {...}` 行として出力する。その値は、測定値を出力する実行の結果としてここに追記する。
この表は記録した実行のコミットの結果であり、後続コミットの合格を意味しない。

**debug ビルドの Backend とスタック**: 通し試験と SCM 試験が release ビルドの Backend を使うのは、
debug ビルドが Windows の 1 MiB の主スレッドスタックを溢れさせるためで、この変更で導入したものではない。
`main`（`60f6a98f`）でも、`nats_role_conformance.rs` の `backend_exe()` と `integration.yml` に
`783bfcc7` 以降同じ記述があり、conformance 手順は release ビルドを使っている。作成環境（Windows、
非昇格、ミラーは未設定）で `60f6a98f` とこの変更のそれぞれの debug ビルドを同じ最小設定で起動し、
どちらも JetStream の bootstrap の直後に `thread 'main' has overflowed its stack` で終了することを
確認した。既存の問題として報告するにとどめ、この変更では直さない。
`backend_scm_stop_during_a_checkpoint_keeps_one_complete_record` は、停止がその置換を中断したことを
ログで確認する。停止フックが処理中のコミットを止めた場合に限り、ミラーは
`publisher trust mirror local I/O stopped`（`result="stopped" stage="commit"`、ロック待ちの放棄は
`stage="lock_wait"`、Windows のみ）を記録する。staging の観測からサービスの停止検知（最大 0.5 秒）
までに 2 秒の共有違反予算が尽きた場合は、その予算切れがログにあることを確かめたうえで
サービスを再起動して次の試行で停止し直す（最大 3 回）。

**未試験**: 電源断、実配備ホスト、固定ローカル NTFS 以外のボリューム、SCM の Shutdown 制御、
flush の途中での停止（外から保持できない）、3 秒の終了待ちを超える flush、Windows の配送カナリア
（Gate 3/4 相当、publisher rotation と root 交代を含む）。

### Gate 3 の使い捨て検証

対象パスの差分を含むブランチを同一リポジトリへ push し、`main` 宛てに
`gh pr create --draft --base main --head <branch>` でドラフト PR を作る。
**Publisher trust Gate 3** の **Linux delivery canary** と
**macOS arm64 delivery canary**（`macos-15`、ネイティブ Darwin arm64 を実行時にも確認）
が走る。ready 状態の PR と fork では実行されない。PR 作成前に証跡がないのは正常で、
arm64 ランナーが割り当てられずに取り消されたジョブは未実行（合格でも不合格でもない）。

両ジョブは同じ順序付き 15 ケースを、実ビルドの Backend・Agent・CLI、固定版の
NATS 2.14.3 users broker、インストーラーが描画した opt-in ACL、試験専用の鍵、
双方のストアへ独立に適用した基準 state と明示的なストリーム初期化で試す。
macOS では最初のケースに先立ち、健全な基準を対照に、所有者不一致、非 sticky の
書込可能な祖先、緩い mode、シンボリックリンク・ハードリンク、mode を変えない実
extended ACL（ファイル、ストア、祖先）が読み戻しと公開スナップショットの両方で拒否
されることも確かめる。試験領域以外の祖先や製品の検査は変更しない。

合格と判断する前に、同じ PR head と該当試行のジョブが両方成功していることを確認し、
ジョブサマリーとそれぞれの artifact を照合する。

* Linux: `publisher-trust-gate3-<head SHA>-<run attempt>`
* macOS: `publisher-trust-gate3-macos-arm64-<head SHA>-<run attempt>`
* 両方: `tested_sha` と `pr_head_sha` が PR head に一致し、`job_url`・`run_attempt`・
  `os`・`os_version`・`arch` が該当ジョブと一致すること。`passed: true`、
  1 件成功かつ ignored 0、全ケース合格、両窓の `observed_start_to_readback_ms` が
  耐久 read-back まで 120 秒以内であること。起点はミラーの公開確認、または
  Backend 停止中の users 認証済み Agent 再接続の観測時点。ソース適用・遮断解除からの
  `attempt_to_readback_ms` は別に記録する。

Linux は従来どおり subreaper と hosted cgroup を使う。macOS は `/private/tmp` 直下の
所有者専用 `0700` 領域にコマンドのプロセスグループを登録してから実行する。正常終了、
期限切れ、中断時に TERM → KILL と消滅確認を単調時計で制限し、監督が強制終了した場合は
独立した `always` ステップで登録済みグループを回収し、消滅を確認してから試験領域を削除する。回収を確認できなければ
`cleanup_failed` として macOS の artifact を公開しない。別セッションや別グループへ
離脱した子（Agent のジョブランチャーが起動する子を含む）は残り得る。集中試験では
この限界も確認する。macOS の最終境界は使い捨て VM の破棄であり、Linux の cgroup と
同等ではない。

ローカルのネイティブ Linux では `python3 scripts/ci/magi-e2e.py --publisher-trust-gate3 gate3.json`
で同じシナリオを実行できる。macOS で再現する場合は使い捨て arm64 VM 上で、同じコマンドの前に
`export GATE3_WORK_PARENT="$(umask 077; mktemp -d /private/tmp/k-g3.XXXXXX)"` を実行し、
終了後は成功・失敗にかかわらず `python3 scripts/ci/magi-e2e.py --publisher-trust-gate3-cleanup`
を実行する。所有者検査には使い捨て VM の非特権ユーザーからの `sudo -n chown` を使う。
固定版 broker の入手元は既存の CI ピンと同じで、必要なら `KANADE_TEST_NATS_SERVER` で取得済みの
同版を指定する。

ランナーの失敗は固定値の `stage` と `reason` で表示する。試験失敗時は、記録済みの
成功ケースに続く `next_case` も出す。子プロセスの出力、エラー原文、設定やペイロードは
ジョブサマリーや artifact に含めない。ホストのジョブは毎回新しい出力先を使い、過去の
report をアップロードしない。ローカルで出力先を再利用する場合、古い report の削除に
失敗したら中止する。JSON とジョブサマリーの書込・close が成功してから report を
原子的に公開する。
サマリー自体は合否の判定に使わず、ジョブの結果と公開後の artifact を照合する。
ドラフトの成功は使い捨て環境のみの証跡であり、実機カナリアや本番展開の承認ではない。
マージにはオーナーの承認が必要。

### Gate 4 の使い捨て検証: publisher rotation と失効

上記の同一リポジトリのドラフト PR で、両 OS のジョブは Gate 3 の全 15 ケースに続き、
別の `rotation_canary` を同じハーネスで実行する。固定版 users broker、インストーラーが
描画した ACL、実 Backend・Agent・CLI と試験専用鍵だけを使う。二つの Agent に別々の
プロキシと保護ストアを用意し、認証済み主接続の ID と CID を broker で照合する。
共通名の補助接続を個々のホストの証拠にはしない。

1. CLI で Backend ストアに新旧鍵を有効にした後継を適用する。公開確認から共通の
   120 秒以内に両 Agent の耐久確定ログと、開き直したストアの root ID・trust set・
   sequence・digest が一致することを確認する。同一の新旧署名済みパッケージが両方の
   ストアで既存のローカル admission fixture を通ることを確認してから次へ進む。
2. 一方の Agent を切断して旧鍵を恒久失効させる。接続中の Agent だけを反映済みとし、
   旧鍵の署名は失効として拒否、新鍵の署名は受理されることを確認する。
   **切断中のホストに失効は即時には効かない。** 切断機は最後に確定した重複 state を
   保持し、この確認時点では未反映（成功台数は 1/2）。その state が有効な間は
   旧鍵の署名もローカル認可を通り得る。
3. Backend の停止を待って切断機を再接続する。新しい認証済み主接続の観測から
   120 秒以内に同じ失効 state の耐久読み戻しを確認し、旧鍵の拒否と新鍵の受理を
   確認してから反映済み（2/2）とする。
4. 両 Agent を切断したまま再起動する。それぞれの同期ワーカーが保護ストアを読み、
   broker への接続を試みて失敗したことを待ってから、再取得せず失効と root pin が
   残ることを確認する。
   再接続後、失効記録だけを落とす候補と旧鍵を再有効化する候補を順に broker に投入する。
   いずれも同じ root・trust set で署名された有効期間内の上位 sequence とし、各 Agent の
   取得と拒否、確定済み state と pin の不変を確認する。

証跡は Gate 3 と別の `publisher-trust-gate4-<head SHA>-<run attempt>`（Linux）と
`publisher-trust-gate4-macos-arm64-<head SHA>-<run attempt>` に保存する。両ジョブの
成功と後片付けを確認し、同じ head SHA・該当試行の Gate 3 / Gate 4 artifact を
照合する。Gate 4 では 1 件成功・ignored 0・全 6 段階完了と、固定のホスト枠 `a` / `b` の
判定を確認する。`readback_ms` は公開確認または認証済み再接続の観測から耐久読み戻し
までの経過時間で、120,000 ms 以下であること。macOS ランナーが割り当てられないまま
取り消されたジョブは未実行。ドラフト PR 作成前に hosted 証跡がないのは正常。

使い捨てのネイティブ Linux または macOS arm64 VM では、上記 Gate 3 のローカル手順の
実行オプションを `--publisher-trust-gate4 gate4.json` に替えて再現できる。macOS では
新しい `GATE3_WORK_PARENT` を使い、終了後は同じ `--publisher-trust-gate3-cleanup` を実行する。
ローカル認可 fixture は常駐 Agent の admission への組み込みではなく、root 交代・typed
操作・`deploy apply` はこの検証の対象外。

### Gate 4 の使い捨て検証: root 交代

同じドラフト PR の両ジョブで、publisher rotation の後に独立した root 交代
カナリアを実行する。固定版 NATS 2.14.3 の users broker、同じ opt-in ACL、実
Backend・Agent・CLI と試験専用鍵を使う。管理切替であって、配送が root pin を
作成・置換する試験ではない。

1. 旧ミラーの条件付き更新を実 broker で確定させる一方、専用プロキシで対応する
   成功 ACK だけを落とす。応答不明のまま切替を要求し、旧ストリームを退役させる前に
   拒否され、旧世代が変わらないことを確認する。プロキシが見た ACK は管理者の
   解決証拠にしない。旧ミラーを停止し、再接続も遮断して broker 側で接続の終了を
   確認した後、独立した管理接続で旧世代・revision・署名付き `current` を読み戻す。
2. 検証した旧 `current` と各ストアを退避する。最大 sequence、最大 `issued_at`、
   追加の失効は異なる観測元に置き、一つの旧 state のコピーでは基準を満たせないようにする。
   trust set、最大 sequence、最大 `issued_at`、失効の和集合を、旧ストリームの
   退役前に所有者専用の管理記録へ保存して同期する。同じ trust set、最大値より大きい
   sequence、後退しない `issued_at`、全観測の失効を持つ基準を新 root で署名し、
   新 pin と基準を別の保護ストアへ管理操作で耐久確定する。
   残存する旧 `current` が新 pin で拒否されることを確認する。証跡ではミラーの
   署名済み state の検証失敗（`verification_failed`）と、Agent の `root_mismatch`
   を区別する。また、`current` のキーだけを削除しても履歴が残って通常ミラーも
   明示初期化も進まないことを確認する。この二つは
   使い捨て環境でのみ行う負例であり、上記の本番向け管理切替の手順ではない。
3. 旧ストリームを退役させ、同じ ACL に適合し、件数と最終 sequence がともに
   ゼロの新ストリームを作成する。管理記録を開き直し、Backend の保護ストアから
   読んだ各基準と照合する。sequence が最大値と同じ、`issued_at` が後退、失効の
   一件が欠落という候補をそれぞれ拒否し、ストリームが空のままなのを確認する。
   管理記録の条件を満たした基準でだけ実 CLI を一度実行して明示初期化し、root ID、
   trust set、sequence、正規 digest を独立に読み合わせる。事前配置した基準を
   配送の成功に数えず、後継の通常ミラーによる非ゼロ revision の CAS が公開確認
   されてから、共通の 120 秒以内に A/B の耐久確定ログとストアを開き直した
   読み戻しの一致を確認する。旧 pin の C は旧 pin と最終確定値を保持し、未切替
   と記録する。C の再接続は拒否を実測するためのカナリア限定の負例であり、
   実運用では未準備ホストの同期を再開させない。
4. A/B を切断して再起動し、各新プロセスの同期ワーカーが保護ストアを読んだ
   後の broker 接続失敗を待ってから、再取得なしに確定値と新 pin が保持される
   ことを確認する。通常ミラーを止めて A/B を再接続し、旧 root 署名、下位
   sequence、累積失効の欠落を一件ずつ投入する。各候補の取得 revision と拒否、
   確定値と pin の不変を照合する。既存のローカル admission fixture で失効鍵の
   拒否と有効鍵の受理を確認する。常駐 Agent の admission は試験対象外。

証跡は `publisher-trust-gate4-switchover-<head SHA>-<run attempt>`（Linux）と
`publisher-trust-gate4-switchover-macos-arm64-<head SHA>-<run attempt>` に分ける。
上記の既存カナリアと同様に head SHA と試行を照合し、独立した後片付けと両ジョブの
成功、テスト 1 件成功・ignored 0、全段階の完了、A/B の共通時間窓と C の未切替を
確認する。ランナーが割り当てられずに取り消されたジョブは未実行。

ローカル検証では、Windows の管理下の Cargo で Linux x86-64 向けに実バイナリと
`nats_role_conformance` をビルドし、同ターゲットの `cargo clippy --locked
--target x86_64-unknown-linux-gnu -p kanade-agent --test nats_role_conformance -- -D warnings`
が成功した。WSL Linux 上で、固定版 NATS 2.14.3 とインストーラーが描画した ACL を使い、
root 交代カナリアは 1 件成功・ignored 0、証跡は全 11 段階を通過した。
macOS arm64 向けの同じ lint は依存 crate のネイティブビルドが
`xcrun` を必要とするため Windows では完了せず、macOS の実行も未実施。
ドラフト PR の hosted 両ジョブと実機カナリアはこの検証に含めない。

使い捨てのネイティブ Linux または macOS arm64 VM では
`python3 scripts/ci/magi-e2e.py --publisher-trust-gate4-switchover gate4-switchover.json`
で実行する。macOS では Gate 3 のローカル手順どおり新しい `GATE3_WORK_PARENT` を
用意し、成否にかかわらず同じ `--publisher-trust-gate3-cleanup` を実行する。
JSON 証跡パーサーの集中試験は
`python3 -m unittest discover -s scripts/ci -p test_magi_e2e.py -k gate4`。

実機 Linux/macOS の 120 秒カナリア、実環境での publisher の重複・失効、root の管理切替は
未通過。使い捨ての検証でこれらを代用しない。最初の正常観測を含め欠落、期限接近（残り 24
時間未満）、sequence/digest 不一致、保存未確定、または 120 秒超過があれば拡大しない。
配送だけを停止できることを確認し、停止しても確定値と root pin は保持する。この実装では
配備・信頼の登録・本番 broker の操作を行わない。

### Windows の Gate 4

Windows Integration の昇格した専用ジョブで、上記と同じ `rotation_canary` と
`root_switchover_canary` を直列で実行する。単一の使い捨てランナー上で、独立した Agent
プロセスと保護 NTFS ストアを 2 台または 3 台分用意する。release Backend と実 Agent
の停止は SCM の正常停止とプロセス終了で確認する。root pin は内容だけでなく、
ボリュームシリアルと NTFS ファイル ID も比較する。Windows でも公開確認または
認証済み再接続の観測から耐久読み戻しまでの上限は 120 秒であり、切断中の Agent は
失効未反映、旧 root の Agent は交代未反映と報告する。
交代後の後継 state が取得可能な間に、基準 state とロックはあるが pin がない別 Agent も
起動する。認証済み接続と同期の `no_pin` を確認し、正常停止後に pin が作られず、
基準 state とロックが変わらないことを `prepared_hosts_resumed` の条件に含める。

使い捨ての Windows ホストの昇格シェルでは、既存と同じ二つのエントリポイントで実行する。

```powershell
python scripts/ci/magi-e2e.py --publisher-trust-gate4 gate4.json
python scripts/ci/magi-e2e.py --publisher-trust-gate4-switchover gate4-switchover.json
```

対象コミットの hosted Windows 実行は JSON の `tested_sha`、`job_url`、`run_attempt` で
照合する。同じ試行の `publisher-trust-gate4-windows-x64-<SHA>-<run attempt>` にある
`rotation.json`（全 6 段階）と `switchover.json`（全 11 段階）の `readback_ms` を確認する。
失敗時も、後片付けが成功した場合は生成済みのサニタイズ済み JSON を取得できる。
この変更では hosted Windows での実行結果は未取得。仮に両ケースが成功しても、
電源断、実配備 host 間の通信・収束、本番鍵・broker、常駐 Agent の admission や
package 取得を実証するものではない。
