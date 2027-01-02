# 承認済み deployment artifact の NATS 配送（#1725 / #1723）

Agent は NATS だけを使う。HTTP クライアント、Backend URL、ダウンロード用の
資格情報は持たず、Agent role には確定ストア `OBJ_app_packages` の読取権限もない。
承認済み plan が参照する成果物だけを、Backend が専用 Object Store
`deployment_artifacts`（stream `OBJ_deployment_artifacts`）へ写す。
Agent はこの専用ストアだけを読む。

**写しは配送経路であって、権限ではない。** Agent はインストール前に、#1820 の
経路で署名済み envelope、承認済み plan、現在のローカル publisher trust、
manifest、digest、size をすべて検証する。専用ストアに置かれたことは、
インストールしてよい根拠にならない。

## 全 Agent が読める

Agent は全台で一つの broker role（`agent`）を共有する。broker は Agent を個別に
区別できないため、専用ストアに置かれた承認済み成果物は**全 Agent から読める**。
どの Agent がインストールするかは、plan の対象指定と Agent 側の検証で決まる。
読めることは対象であることを意味しない。

写しの作成中は、確定前のチャンクがランダムな nuid の subject に存在する。
grant は専用 stream に限られた direct GET なので、nuid を推測した Agent は
確定前のチャンクも読める。中身は、承認済み plan が参照する確定済み成果物の
バイト列そのものである。

## Backend（既定無効）

| 環境変数 | 意味 |
| --- | --- |
| `KANADE_DEPLOYMENT_ARTIFACT_DELIVERY=enabled` | 明示的に有効化する。未設定または `disabled` なら、ストアの作成も worker の起動もしない |
| `KANADE_DEPLOYMENT_ARTIFACT_MAX_BYTES=<bytes>` | 有効化時に必須。ストア全体の上限で、stream の `max_bytes` にも適用する。成果物本体に加え、broker が保存する subject、ヘッダー、ObjectInfo、メッセージごとのオーバーヘッドも数える |

起動時にストアを作成または検査する。検査項目は file storage、discard-new、
期限なし、メッセージ数上限なし、direct GET あり、転送設定なしの各条件である。
broker に接続できない場合や条件に合わない場合は、理由をログに出し、
最大 60 秒間隔で開始を再試行する。Backend の再起動は不要。

worker は単一で直列に動く。起動時、承認・失効の直後、承認済み plan の
最も近い期限、60 秒ごとの各時点で調停する。参照集合は毎回 SQLite から
計算し直す。対象は `approved` かつ期限前で、配送対象 role（現在は Admin CLI
のみ）の plan である。Client / Backend の成果物も同じ形式で扱えるが、
有効にしているのは CLI だけ。Agent の self-update は従来の経路のまま。

- **写す**: plan が確定済み成果物に束縛されていること（identity、integrity、
  署名付き manifest の digest）を確認する。台帳 `deployment_artifacts` に新しい
  nuid を `copying` として記録してから、digest と size を検証しつつチャンクを
  書く。32 チャンク（4 MiB）ごとに plan を読み直し、束縛する plan が
  なくなっていればコピーを最後まで続けずに中断して、チャンクを削除する。
  次に書き込みトランザクション内で plan を再確認し、ObjectInfo を
  expected-last-subject-sequence=0 で一度だけ公開する。ObjectInfo には
  確定レコード `kanade.artifact.v1`（manifest 原文を含む）をそのまま写す。
  再確認時点で plan が失効・期限切れなら何も公開せず、チャンクを削除する。
  公開の直前に時計を読み直し、残りの有効期間が公開の待ち時間の上限
  （下記の書き込みロックの予算、20 秒）以下なら公開しない。
  公開は、再接続しない専用の接続で行う。共有クライアントは再接続の間
  要求をキューに保持し、復旧後に送るため、期限切れや失効の後に公開され
  得る。専用の接続は 2 回目の CONNECT を拒否するので、公開の試行が
  戻った後に、まだ送っていない要求が送られることはない（送信済みで
  応答だけが失われた場合は、下記の再起動時と同じく採用または削除する）。
  purge も同じ専用の接続で行い、その時点で最新のメッセージのシーケンスまでに
  限定する。遅れて broker に届いた purge が、後から公開された世代を消すことは
  ない。削除の purge が失敗した場合（送信済みかどうか分からない場合を含む）は、
  写しが残る保証がないので、ロック解放前に台帳を `deleting` として確定する。
  その後に成立した承認には、次回の調停が削除を完了させてから新しい世代を写す。
  書き込みは、調停開始時の一覧ではなく、コピー開始時点で束縛する plan が
  あることを確認してから始める。最初のチャンクは、plan を再確認した書き込み
  ロックの中で書くので、それより前に成立した失効では何も書かれない。
  公開から戻った時点で最後の期限を過ぎていれば、トランザクションを
  終える前に取り下げる。公開直後の失効は、次回の調停で取り除く。
- **書き込みロックの予算**: SQLite の書き込みトランザクションを保持したまま
  broker を待つ処理（最初のチャンク、公開、公開後の取り下げ、削除）は、
  ロックを取ってから合計 20 秒以内で打ち切る。SQLite の busy timeout（30 秒、
  `shutdown::BUSY_TIMEOUT`）より短いことはコンパイル時に検査している。
  公開と purge に使う専用の接続は、ロックを取る前に開く。broker が遅くても、
  承認・失効など Backend の他の書き込みが busy timeout で失敗することはない。
  打ち切ったときの扱いは個別の失敗と同じで、公開は結果不明（行は `copying`
  のまま、次回に採用または削除）、削除は `deleting` の確定、最初のチャンクは
  コピーの中止になる。
- **遅れて届いた公開**: 送信済みの公開が応答期限を越えて遅れ、その間に plan が
  失効して復旧がチャンクと台帳の行を削除した後に broker へ届くと、チャンクの
  ない ObjectInfo が一時的に見える。broker に届いてしまった要求は取り消せない
  ので、この窓は残る。Agent は本体を取得できずインストールに失敗するだけで、
  台帳にない ObjectInfo として次回の調停で削除される。その後の承認には、
  通常どおり新しい写しを作る。
- **消す**: 参照する plan がなくなったことの再確認から、ObjectInfo、チャンク、
  台帳の削除までを、一つの書き込みトランザクション内で行う。並行する承認は
  この間 SQLite の書き込みで待たされる。再確認より先に確定した承認は写しを
  残し、後から確定した承認は削除の完了後に成立して、次回の調停で写し直される。
  削除が途中で中断した場合はロールバックされ、次回の調停で削除をやり直すか、
  その時点で plan が必要とすれば写しを作り直す。
- **再起動**: `copying` の行は、公開済みの ObjectInfo があれば採用し、
  なければチャンクを削除する。broker が公開を受理して応答だけが失われた
  場合も同じで、再公開せずに保存済みの世代を採用する。デコードできない
  ObjectInfo は削除して写し直す。台帳と異なる nuid を指す ObjectInfo は
  削除するが、そこに書かれたチャンクは信用せず削除しない（どの行も記録して
  いなければ、下記の台帳にないデータとして削除する）。損傷した写しの作り直しで残った `deleting`
  の行は、削除を完了させる。台帳にない ObjectInfo とチャンクは削除する。
  `ready` の行は ObjectInfo、調停ごとに数えたチャンク数（一部の欠損も検出する）、
  確定レコード、digest を照合し、プロセスごとに一度は本体を再ハッシュする。
  欠損や改ざんがあれば作り直す。broker やストアの読み取り失敗は損傷と
  みなさず、写しを残したまま次回に再確認する。一つのキーの失敗で、
  他のキーの配送や削除は止まらない。
- **容量**: 新しい写しが上限を超える場合は
  `deployment artifact store full` で拒否する。有効な plan が必要とする写しを
  追い出すことはない。必要量は本体にチャンクと ObjectInfo の各メッセージの
  subject、ヘッダー、ObjectInfo 本文、メッセージごとのオーバーヘッド
  （NATS 2.14.3 の file store は 34 バイト、ここでは 64 バイトで見積もる）を
  加えた値で、台帳の `size_bytes` に記録する。broker が上限で途中拒否して
  毎回コピーをやり直すことはない。broker の discard-new は最後の防壁として働く。
- **確定ストアには書かない**: `OBJ_app_packages` は読むだけで、削除や purge は
  専用ストアに対してだけ行う。
- **単一 Backend 前提**: 台帳は、このストアに書く Backend が一つだけであることを
  前提にしている。

## broker の明示 opt-in

正本は `configs/nats-server.users.conf` にある Agent publish allow の一行で、
既定ではコメントアウトしてある。

```text
# DEPLOYMENT_ARTIFACTS: "$JS.API.DIRECT.GET.OBJ_deployment_artifacts"
```

最小権限は固定版 NATS 2.14.3 で実測して決めた。ObjectInfo は last_by_subj で、
チャンクは seq + next_by_subj で、どちらもこの subject の body 指定で読む。
consumer 作成、stream info、stream 管理、書込み、削除、purge、subject 指定の
direct GET、`OBJ_app_packages` の読取はすべて拒否される
（`deployment_artifact_acl_is_an_exact_one_grant_opt_in`）。
token モード、breakglass、既存の grant は変更しない。

切替の規則は publisher trust（#1806 / #1808）と同じで、設定は独立している。

| 操作 | Linux バンドル | Windows フォルダ配備 |
| --- | --- | --- |
| 有効化 | users モードで `KANADE_NATS_DEPLOYMENT_ARTIFACTS=enabled` を付けて `setup.sh` | `deploy-nats.ps1 -UseNatsUsers -DeploymentArtifacts enabled` |
| 維持 | 指定せずに再配備 | `-DeploymentArtifacts` を省略（記録を再利用） |
| 無効化 | `KANADE_NATS_DEPLOYMENT_ARTIFACTS=disabled` | `-UseNatsUsers -DeploymentArtifacts disabled` |
| 有効な状態から token モードへ | `KANADE_NATS_AUTH_MODE=token` と `=disabled` を同じ実行で指定 | `-UseNatsToken -DeploymentArtifacts disabled -NatsToken <token>` |

記録先は、Linux が `/etc/kanade/nats-deployment-artifacts`（root 所有、`0600`）、
Windows が 64-bit `HKLM\SOFTWARE\Kanade\Nats` の `DeploymentArtifacts`。
無効化は設定を書き換える前に記録するので、配備が途中で失敗しても、次の再配備で
権限は復活しない。記録のないまま手で grant を有効にした設定は、明示指定が
あるまで上書きを拒否する。token モードでの有効化も拒否する。
Linux は稼働中の broker を再起動しないので、反映には
`sudo systemctl restart nats-server` が必要。

## 配送の停止

Backend の `KANADE_DEPLOYMENT_ARTIFACT_DELIVERY` を `disabled` にすると、
worker は起動しなくなる。既存の写しは削除されず、ストアにも期限はない。
broker の grant が有効なままなら、plan が失効・期限切れになった後も、
Agent は既存の写しを読み続けられる。停止時に自動で削除する処理はない。
読み取りも止めるには、次の手順を管理者が行う。

1. Backend で `KANADE_DEPLOYMENT_ARTIFACT_DELIVERY=disabled` を設定して
   再起動する。worker が止まり、新しい写しは作られない。
2. Agent の読み取り権限を外す。上の表の「無効化」で再配備し、Linux では
   `sudo systemctl restart nats-server` で反映する。これで Agent は
   ストアを読めなくなる。
3. 写しを消す。ストアには承認済み成果物の写ししかなく、確定ストアとは
   別の stream なので、stream ごと削除してよい。管理者の資格情報で
   `nats stream rm OBJ_deployment_artifacts` を実行し、Backend の SQLite で
   `DELETE FROM deployment_artifacts;` を実行して台帳を空にする。
   `OBJ_app_packages` は削除しない。

再び有効にすると、Backend が起動時にストアを作り直し、その時点の承認済み
plan が参照する成果物を写し直す。手順 3 で台帳を空にしなかった場合も、
行は欠けた写しとして作り直されるので、配送は再開する。

## Agent

`native_install/acquire/source/nats.rs` の `NatsSource` が、既存の `PackageSource`
境界を専用ストア上で実装する。対象は Linux x86_64/aarch64 と macOS arm64 の
Admin CLI。各 part は同じ ObjectInfo から取り出し、最初に読んだ nuid と
一致することを要求する。ObjectInfo は、専用 bucket であること、
削除マーカーや link でないこと、nuid が英数字だけであること（subject の
ワイルドカードや区切りにならない）、size が確定レコードと一致し 0 でないこと、
チャンク数が size を 128 KiB で割った切り上げと一致すること、digest が確定
レコードと一致することを満たさなければ拒否する。各チャンクも 128 KiB を
超えてはならない。size、idle、全体時間、取消の各上限は既存の `fetch` が
課す。Windows は取得や書込みの前に `unsupported_platform` で拒否する。

## Agent での受信（#1724、既定無効）

稼働中の Agent は、`agent.toml` に次を明示したときだけ、署名済みの
`deploy_cli` コマンドを受け付ける。

```toml
[publisher_trust_sync]
store_dir = "/var/lib/kanade-agent/publisher-trust"   # 絶対パス。同期の有効化は別

[typed_deploy]
enabled = true
```

`store_dir` はどの祖先にも symlink を含まない実パスで書く。macOS の `/var` は
`private/var` への symlink なので、macOS では `/var/...` ではなく `/private/var/...`
（例: `/private/var/lib/kanade-agent/publisher-trust`）を指定する。`/var/...` のままでは
ストアが symlink の祖先として拒否し（この検査は緩めない）、Agent のログには起動時の
警告と、拒否した祖先のパスと `/private/var/...` を指定するよう求める理由が残る。
Agent 自身のデータディレクトリ（`KANADE_AGENT_DATA_DIR`、macOS の
標準は `/var/lib/kanade-agent`）はこの対象ではない。Agent は配下の取得用
staging ディレクトリ `typed-deploy` を作成した後に一度だけ実パスへ解決して使うため、
plist を変える必要はない。

**配線済みの範囲**

- コマンドは自己完結している。`kanade.command.v2` の署名済み bytes が、
  承認済み plan の内容、plan が承認した job manifest、承認者と revision を
  `deploy_evidence` として運ぶ。Agent は plan と job の digest を再計算し、
  `deploy_authorization` と照合する。broker 権限、HTTP、新しい trust root は
  追加していない。
- Agent が自分で確かめること: 署名（通常コマンドの署名強制設定に関係なく必須）、
  宛先がこのホストの pc_id と完全一致すること、envelope の期限と鍵の年齢、
  plan の構造・digest・job との束縛、plan の有効期間、plan の対象にこのホストの
  pc_id が含まれること、このホストの platform（Linux x86_64 / aarch64、
  macOS arm64）向けの `deploy_cli` であること。これ以外（Windows、他 role、
  他 platform、未知の操作、bare / legacy / 未署名 / 期限切れ / 改ざん /
  256 KiB 超）は ledger に記録せず、何も取得・書込み・報告しない。
- Agent が確かめられず、Backend の署名が保証する事実: plan が承認済みで未失効で
  あること、配送した operator の現在の権限、対象ごとの preflight、Backend の
  単回適用台帳。Agent は他ホストの inventory などを自分で検証したものとして
  扱わない。
- 既存の admission ledger に記録し、同じ排他区間で plan を占有する
  （`admission/typed-plans/`）。同じ plan は別の request id で届いても
  二度目は `Conflict` で、このホストに一回しか入らない。同じ plan を再度適用
  するには新しい plan が必要になる。記録が確定してから Accepted を結果 outbox
  に入れ、配信を ack する。
- 実行は専用の 1 worker で直列化し、heartbeat と他のコマンド処理を止めない。
  #1830 の `NatsSource` で取得し、ローカルの publisher trust store
  （`[publisher_trust_sync] store_dir`）と固定 platform installer に渡す。
  installer に入る直前に ledger を `Launching` にする。各 handoff で、その時点の
  command keyring による envelope、plan 期限、現在の trust、取消を再確認する。
- 結果は既存の result outbox を通るので、切断中も失われない。Accepted は
  `<request_id>.accepted.json`（終了コード 120、`skipped: true`、決定的な
  result id）で、終端結果とは別の行になる。終端結果の stdout は
  `kanade.typed_deploy.v1` の JSON で、`status` は `installed_verified`、
  `unverified`、`refused`、`deferred`、`failed`、`timeout`、`cancelled`、
  `rolled_back`、`interrupted`、`recovery_required` のいずれか。`code` は固定の
  理由コードで、例外の文言、パス、署名済みの証拠、秘密は含めない。各理由コードが
  表す `status` は 1 つだけ（例: `revoked` は常に `cancelled`）。
  終了コード 0 は `installed_verified` だけ。既に同じ版が導入済みの no-op は
  CLI を実行しないので版が観測されておらず、`unverified`（理由コード
  `no_op_not_observed`）として成功と区別する。
- 再起動時は、ledger の `Pending` を現在の鍵・trust・plan 期限で再検証して
  再実行する。`Launching` は再取得も再インストールもしない。installer の lock
  を取り、installer 自身の journal 復旧を通してから、journal と実際の receipt・
  executable を照合して結果を出す（committed で一致すれば `installed_verified`、
  復元済みなら `rolled_back`、この実行の journal がなければ `interrupted`、
  それ以外は `recovery_required`）。ledger だけを根拠に成功を出さない。
- 既存の kill（`kill.<exec_id>`）は ledger への記録と Accepted の送出より前に購読してラッチするので、
  前のデプロイの後ろで待っている間に送られた kill も取りこぼさない。記録がまだ
  `Pending`（installer に入る前）の間に届いた kill は、まず `cancelled` の結果として
  ledger に永続化し、それができてから初めて kill として扱い報告する。書込みが
  失敗している間は再試行し、その間は途中で ledger が回復しても `Launching` に
  進ませない（`cancelled` で終わる）ので installer にも入らない。ただし kill は
  再配信されないので、永続化できないまま Agent が落ちると、その kill は失われる
  （kill の受信は永続化して初めて受け付けたとみなし、それまでは報告しない）。永続化した後で落ちても、再起動時にその記録は再実行
  されない。`Launching` になった後の kill は従来どおり installer の handoff で効き、
  結果は journal から読む。kill と `script_status` の失効は、開始時、取得中、
  installer の handoff の各時点で効く（`script_status` の失効は永続化しない）。
  installer の journal に入った後の transaction は、完了するか rollback する。
- ledger の書込みは、rename の後のディレクトリ同期が成功して初めて確定とみなす。
  同期に失敗したら、そのディレクトリを読む次の操作（admission、plan claim、
  kill の記録、`Launching`、終端結果）がまず同期をやり直し、成功するまで何も
  報告も開始もしない。起動直後は前のプロセスが同期前に落ちた可能性があるため、
  最初の読取りの前に同期する。起動時の同期が失敗しても、結果のない記録は
  worker に渡す（その先の遷移はすべて同期をやり直す）が、既に記録された結果の
  再送は同期が成功してから定期メンテナンスが行う。
- 署名された job の `timeout` は、取得と handoff の検査全体を上限づける
  （取得そのものの上限 300 秒より短い場合はそちらが優先）。超過は `timeout` /
  `package_timeout`。
- 終端結果は、ledger に永続化できてから初めて outbox に入れる（ledger の書込みが
  失敗している間は報告しない）。worker はそれまで次のデプロイに進まないので、
  単一の installer journal が、それが証明する結果の永続化より先に上書きされる
  ことはない。再起動時は、中断したインストールを、未開始のものを実行する前に
  必ず先に読み戻す。
- 承認の根拠になるのは Backend の通常のコマンド鍵だけで、監査対象
  （break-glass）鍵で署名された typed コマンドは記録して拒否する
  （`audited_key_refused`）。

**既定で無効なもの、制約**

- `[typed_deploy]` が無い・不正・`false`、Windows、非対応 platform、
  `store_dir` 未設定または相対パスのいずれかなら無効で、typed envelope は
  これまでどおり全て拒否する。無効のまま再起動すると、残った typed 記録は
  未開始なら `typed_deploy_disabled`（`refused`）、開始済みなら
  `disabled_after_launch`（`recovery_required`）で閉じる。
- **root の Agent だけ**が有効にできる。root でなければ起動時に `root_required`
  で無効のままになり、ログに固定理由が出る。
- 配置先は OS ごとの固定値で、コマンド・環境変数・config・plan からは取らない
  （下の「固定の本番配置先」）。debug build だけが読む
  `KANADE_TEST_TYPED_DEPLOY_ROOT`（一時ディレクトリに限る）は試験用で、release
  build では選べない。オフライン・試験用の installer 入口は本番 root を拒否する。
- **plan 失効の限界**: 既に署名・送信された envelope は回収できない。Agent が
  kill または `script_status` の失効を受け取らなければ、envelope または plan の
  期限まで実行され得る。配送ストアから写しが消えても、取得済みなら停止の保証はない。
- downgrade した旧 Agent は typed の ledger 記録を読めず、壊れた記録として保持
  する（fail closed）。旧 Agent は新しいコマンドも拒否する。

## 型付き Admin CLI 配信（既定無効）

本番用の鍵の作成・端末への登録・定期更新・復旧の手順は[本番用の署名鍵](publisher-keys-runbook.md)を参照。

成果物のコピーとコマンドの発行は別の opt-in である。Linux x86_64 / aarch64 と
macOS arm64 の Admin CLI 向けに限り、次の条件をすべて満たす必要がある。

| 場所 | 設定 |
| --- | --- |
| Backend | `KANADE_TYPED_DEPLOY_DISPATCH=enabled`。HTTP 認証、上記の成果物配送設定、有効な Backend コマンド署名鍵を設定する |
| Backend | `KANADE_TYPED_DEPLOY_AGENT_KEYS` に、完全一致する `pc_id` をキー、32 バイトの Ed25519 公開鍵を標準 Base64 にした文字列を値とする JSON オブジェクトのファイルパスを指定する |
| Agent | `[typed_deploy] enabled = true` とローカル publisher trust を設定し、`KANADE_TYPED_DEPLOY_IDENTITY` に 32 バイトの Ed25519 seed を標準 Base64 にしたファイルのパスを指定する。seed ファイルの読み取りは Agent に必要な最小限に制限する |
| Broker | 上記の専用ストア読取の opt-in。dispatch のための追加 grant は不要 |

Backend は対象端末の署名済み heartbeat を capability の証拠として検査する。
鍵を失って起動した Agent の明示的な空の報告は、署名がなくても同じ端末の
古い広告を無効にできる。署名のない報告で新たに配信を許可することはない。
Agent の時計が戻っても撤回を適用する。撤回後に再び配信可能になるには、
撤回前の広告より新しい時刻の署名済み広告が必要である。
対象 Agent は現在の Backend コマンド署名鍵を型付き配備に利用できる鍵として信頼する必要がある。
監査専用（break-glass）の鍵は型付き配備には使えない。これは端末ごとのテレメトリー鍵とは別の設定である。
Agent の heartbeat と結果は各 payload の正確なバイト列に対する別添署名を持ち、
共有 broker role だけでは対象 `pc_id` からの報告とみなさない。
Agent のテレメトリー鍵を交換する前に、新規 dispatch を止め、旧鍵を固定した発行済み
コマンド（未受理を含む）の終端を確認する。署名済みの結果は outbox に残っていても
交換前の署名で送信し、Backend も dispatch 時点の公開鍵で検証する。
未受理のコマンドは一致する鍵がないと実行されない。有効期限内に旧鍵を設定し直して
Agent を再起動するか、旧 plan を失効させ、新しい鍵が反映された後に新しい plan を承認する。
受理済みの実行が残っている場合は、旧鍵を設定し直して Agent を再起動し、結果を確定させる。
受理時の鍵との対応が保存されていない開発版の未完了記録があれば、
更新前に旧 Agent で終端まで進めて outbox を空にする。公開済み Backend は
この形式の配備を発行していない。該当する記録を残した場合、新 Agent は
鍵を推測せず記録を保持し、その端末の型付き受信を停止する。

認可された operator は、承認済み plan に対して
`POST /api/deploy-plans/{plan_id}/dispatch` に
`{plan_digest, revision, targets}` を送る。macOS の明示採用では承認した digest に対応する
観測値を `adoption` として添える。`targets` は plan と完全一致する
`pc_id` の集合である。plan の承認、期限、成果物の配信準備、各端末の preflight
が必要で、plan 登録や承認だけでは実行されない。Backend は配送ストアの実データの
サイズと SHA-256 を確認し、同じ配送世代のままの場合にのみ plan を消費する。
`wipe-projector` は再構築と認可・配送記録の復元を一括で確定するため、復元に失敗しても
元の記録が残る。plan は対象ごとに単回適用である。
この経路は Windows、Client、Backend、Agent self-update、汎用ジョブ実行や
Scheduler には適用されない。

CLI では `kanade deploy apply <plan-id>` がこの要求を送る（2027-01-02 にオーナーが
有効化を承認）。plan を `deploy status` と同じく検査し、`pending` の plan は
`--approve` を明示した場合だけ表示した digest と revision で承認する。端末での確認
（`--yes` で省略、端末でなければ `--yes` が必須）の後に dispatch し、
成果物の複製待ちの 503 `deployment artifact is not ready; retry with the same plan`
だけを最大 60 秒再送する。その後 plan を読み直して対象ごとの状態を表示し、
`installed_verified` の場合だけ 0 で終了する。`--no-wait` は受理だけを確認して 0 を
返すが、成功ではない。409 / 422 / その他の 503 は Backend の本文をそのまま表示する。
macOS の明示採用の plan は `adoption` を推測せず拒否する。Admin CLI 以外の role も拒否する。

```sh
kanade deploy plan --job deploy-cli.yaml --artifact cli-artifact.json \
  --pc build-host-01 --plan-id cli-0-80-0 --register
kanade deploy apply cli-0-80-0 --approve        # 表示を確認し y で承認と配信
kanade deploy apply cli-0-80-0 --yes --json     # 再実行は同じ exec_id を返す
kanade deploy status cli-0-80-0
```

Linux の Agent は package の `min_os_version` をカーネルリリース
（`crates/kanade-agent/src/typed_deploy.rs` の `host_os_version`、例: `6.8.0`）と比較する。
distribution の版ではないため、`22.04` のような Ubuntu の版を書いた package は
6.x カーネルの端末で拒否される。macOS では OS の版（例: `14.5`）と比較する。

### macOS での有効化

macOS の Agent は launchd の system daemon（`/Library/LaunchDaemons/com.kanade.agent.plist`）
として動くので、`KANADE_TYPED_DEPLOY_IDENTITY` は plist の `EnvironmentVariables` に
書く（既存の 2 つのキーはそのまま残す。seed ファイルは通常の読み取りなので `/var/...` で
よい）。

```xml
<key>EnvironmentVariables</key>
<dict>
    <key>KANADE_AGENT_CONFIG</key>
    <string>/etc/kanade/agent.toml</string>
    <key>KANADE_AGENT_DATA_DIR</key>
    <string>/var/lib/kanade-agent</string>
    <key>KANADE_TYPED_DEPLOY_IDENTITY</key>
    <string>/var/lib/kanade-agent/telemetry.key</string>
</dict>
```

編集後、plist を読み直させるために service を一度外して登録し直す。

```sh
sudo launchctl bootout system/com.kanade.agent
sudo launchctl bootstrap system /Library/LaunchDaemons/com.kanade.agent.plist
```

`launchctl kickstart -k` は process を再起動するだけで plist を読み直さないため、
追加した環境変数は反映されない。system ドメインでの `launchctl setenv` は SIP に
拒否される。`deploy/macos/setup-agent.sh` を再実行すると plist が置き換わるので、
その後はキーを追加し直す。`agent.toml` の `[publisher_trust_sync] store_dir` は上記の
とおり `/private/var/...` で書く。

実機確認（関連: #1726、#1730）: 2027-01-02 に、テスト鍵を使って Ubuntu 24.04 x86_64 と
macOS arm64 の実機で install と update を確認した。macOS は、この修正の前の Agent に対して
`KANADE_AGENT_DATA_DIR` を `/private/var/lib/kanade-agent` にする回避策を使った場合だけで
あり、回避策なし（標準の `/var/lib/kanade-agent`）の実機確認はまだない。回避策を
使わない場合、修正前の Agent は `package_staging` で失敗する。

### 状況と終端

dispatch の `202 Accepted` 応答、および `GET /api/deploy-plans/{plan_id}` に dispatch
記録がある場合の `dispatch` に、`exec_id`、全体の `status`、対象ごとの `targets` がある。
`kanade deploy status <plan-id>`（`--json` にも対応）はこれを承認、有効期間、
消費記録とは別に表示する。
取得した plan が整合性検査を通れば、配備が未完了・失敗でも終了コードは 0 である。
自動化は終了コードだけで成功とせず、`--json` の `dispatch.status` が `installed_verified` かを確認する。

全体の `status` は `pending`、`running`、`installed_verified`、`failed`、
`revoked` のいずれか。発行・受理・終端は各対象の独立した記録であり、次のように読む。

| 状況 | 確認する記録 |
| --- | --- |
| `pending`（発行待ち） | `published_at` がなく、`delivery_ended` が `null` |
| `dispatched`（発行済み） | `published_at` がある。受理や実行の確認ではない |
| `accepted`（受理済み） | `accepted_at` がある。インストール成功ではない |
| `installed_verified`（検証済み成功） | `terminal.status` が `installed_verified` かつ `terminal.late` が false。全体の成功には全対象が必要 |
| `failed`（失敗） | 成功以外の終端結果は `terminal.status` / `terminal.code` を確認する |
| `no_answer`（期限内の終端応答なし） | `no_answer_before_deadline` が true |
| `delivery_unconfirmed`（配送 ACK 未確認） | `delivery_ended` が `"delivery_unconfirmed"`。受理や終端の報告と併存しうる |
| `revoked`（失効） | plan または全体の dispatch が失効。未実行とは限らない |

`installed_verified` だけが検証済み成功である。応答が失われた場合や、Agent の
outbox から結果が遅れて届いた場合も、`terminal.late` の報告は記録されるが、
期限内の終端応答なしという判定を覆さず、検証済み成功にもならない。
`no_answer`、`delivery_unconfirmed`、`revoked` は実行されなかった証拠ではない。
再試行を決める前に、plan と対象ごとの状態、必要なら端末の配置状態を確認する。
成果物の準備前に断られた場合は、同じ plan・承認 revision で再要求できる。
消費後にやり直す場合は新しい plan を作成して承認を取り直す。
検証済みなら追加操作は不要、拒否や失敗なら `terminal.code` の原因を解消する。
`rolled_back` は以前の版を確認し、`recovery_required`・`interrupted` では再発行より先に
端末の receipt・journal と実ファイルを確認する。

### 停止

個別の配信を止めるには `POST /api/deploy-plans/{plan_id}/revoke` で plan を失効
させる（本文は `{}`、または `reason` を指定）。新たな dispatch を阻止し、既に
配信した実行には既存の kill 経路で可能な限り停止を通知する。通知が届くとは
限らず、Agent が installer を開始済みなら処理が完了または rollback することも
ある。失効は取り消しやロールバックの確認ではない。

新規発行を全体で止めるには Backend の `KANADE_TYPED_DEPLOY_DISPATCH` を外して再起動する。
受信も無効にするには Agent の `[typed_deploy] enabled = false` を設定して再起動する。
成果物のコピーと読取りも止める場合は、別途「配送の停止」の手順を行う。これらの
操作は発行済みコマンドや取得済みバイト列を回収しない。

## 固定の本番配置先（#1726）

| | Linux | macOS (arm64) |
| --- | --- | --- |
| CLI | `/usr/local/bin/kanade`（root:root 0755） | `/usr/local/bin/kanade`（root:wheel 0755） |
| 状態（journal・receipt・backup） | `/var/lib/kanade-agent/deploy/cli/`（0700） | `/Library/Application Support/Kanade/deploy/`（0700） |
| 排他 | `/run/kanade/deploy.lock` と `…/deploy/cli/cli.install.lock` | `/var/run/kanade/deploy.lock` と `…/deploy/cli.install.lock` |

Agent は処理前に毎回、`/` から各 directory を fd 相対・no-follow で開いて検査する
（root 所有・group/other 書込みなし・ACL なし・symlink なし。macOS の標準 `/var` →
`private/var` と `/private/var/run` の root:daemon 0775 だけ例外）。Kanade が作るのは
状態の `deploy`・`cli`（macOS は `Kanade`・`deploy`）、`/usr/local/bin/.kanade-deploy-staging`、
`backup`、runtime の `kanade` と macOS の `/usr/local/bin` だけで、既存の他者所有 directory を
修復・緩和することはない。基準を満たさない場合は次の固定理由で拒否し、operator が
host を直す。

| 理由 | 意味と対処 |
| --- | --- |
| `root_required` | Agent が root でない。root で動かす |
| `unsafe_install_dir` | `/usr/local/bin` またはその祖先が root 所有でない・group/other 書込み可・ACL あり・symlink。所有者と mode を直す（Debian 系で `/usr/local` が `root:staff` 2775 の場合も該当） |
| `install_dir_missing` | Linux に `/usr/local/bin` が無い。作成してから再試行する（macOS は `/usr/local` があれば作る） |
| `unsafe_state_dir` / `state_dir_missing` | 状態領域の基準違反、または Linux の `/var/lib/kanade-agent` が無い。Kanade は後者を作らない |
| `unsafe_lock_dir` | `/run/kanade`（macOS は `/var/run/kanade`）が root 所有でない・他者書込み可・symlink |
| `unsafe_staging_dir` / `unsafe_backup_dir` | `/usr/local/bin/.kanade-deploy-staging` または `backup` が 0700 root でない。中身を確認してから整える |
| `read_only_filesystem` / `noexec_filesystem` | 配置先・状態・lock が read-only、または `/usr/local/bin` が noexec の mount |
| `unmanaged_existing` / `foreign_path` | receipt のない `/usr/local/bin/kanade`、または symlink・他者所有（group を含む）・多重リンク |
| `lock_timeout` | 他の installer が lock を持っている（最大 60 秒待って延期）。何も変えず journal を保持する。既知の制限として、Agent が SIGKILL された瞬間に exec 前だった子 process は、exec か終了まで lock の複製を持つ。特権者がその子を停止させない限りすぐ解け、systemd / launchd の既定設定は再起動前に片付ける |

systemd unit（`deploy/linux/systemd/kanade-agent.service`）は `ProtectSystem` /
`ReadWritePaths` を持たず `/usr/local/bin` と `/var/lib/kanade-agent` に書けるため変更して
いない。保護付きの override を入れた環境では書込みが read-only mount 相当で拒否されるか
`io_error` で巻き戻る。launchd plist にも書込み制限はない。いずれの保護も弱めていない。

### 既存の CLI（移行要件）

receipt のない `/usr/local/bin/kanade`（native install script・package manager・手動
コピー）は、上書き・移動・削除をしない。**Linux の adopt は未対応**で、Kanade 管理へ移すには
operator が既存の CLI を撤去（または package manager で削除）してから配置する。macOS の
adopt は従来どおり明示的で plan に束縛される。Agent・Backend・Client の binary、service、
ユーザー設定、認証情報、PATH には触れない。実行中の旧 CLI process は旧 inode で動き続ける。

**macOS の group に注意。** macOS では新しいファイルが親 directory の group を受け継ぐ。
`/usr/local/bin` の group が `admin` の Mac で root が CLI をコピーすると、その CLI は通常
`root:admin` になり、installer の主体（`root:wheel`）の所有物ではないため `foreign_path`
で拒否される（group が `wheel` で receipt がなければ `unmanaged_existing`）。どちらも
ファイルには触れない。adopt の対象にできるのは、operator が中身を確認して group を
直した後だけである。確認には次を使う:

```sh
stat -f '%Su:%Sg %Lp %i %N' /usr/local/bin/kanade   # 所有者:group、mode、inode
ls -le /usr/local/bin/kanade                        # ACL の有無
shasum -a 256 /usr/local/bin/kanade                 # 期待する公式版の digest と照合
```

確認できたら `sudo chgrp wheel /usr/local/bin/kanade` で group を直す（Linux では
`stat -c '%U:%G %a %i %n' /usr/local/bin/kanade` で確認し、Linux の adopt は未対応のため
上記の移行要件に従う）。Kanade 自身が作るファイルと directory（配置した CLI、staging と
その中身、巻き戻し用のコピー、状態領域、receipt）は、親の group に関わらず作成時に
`root:wheel`（Linux は `root:root`）へ揃えるため、後の update・No-op・復旧が自分の配置を
`foreign_path` として拒否することはない。hosted の e2e は `admin` group の
`/usr/local/bin` でこれを install・update・SIGKILL 後の復旧ごとに確認し、`root:wheel` と
`root:admin` の非管理 CLI がそれぞれ `unmanaged_existing` と `foreign_path` で拒否され、
内容・inode・mode・所有者が変わらないことも確認する。

### 状態の確認と復旧

- 結果は ledger を通して `installed_verified`（`installed` / `updated`）、`rolled_back`、
  `recovery_required`、`refused` などで報告される。理由 code は結果 JSON の `code`。
  本番配置先を拒否した場合（`unsafe_install_dir`、`read_only_filesystem` など）は、
  どのディレクトリが何の理由（所有者・mode・link・mount）で条件を満たさなかったかを
  Agent のログ（`admin CLI install stopped` / `typed deployment refused`）に残す。
- staging（`/usr/local/bin/.kanade-deploy-staging`）が `/usr/local/bin` と別の
  filesystem にある場合（上に mount された場合など）は、swap の前に拒否する。
- 確認: `<状態>/cli.receipt.json`（現在の対）、`<状態>/cli.journal.json`（`body.phase` と
  `body.exec_id`）、`<状態>/backup/`、`/usr/local/bin/.kanade-deploy-staging/`。
  CLI と receipt の `binary_sha256` が一致すれば完全な対である。
- Agent の crash・SIGKILL・再起動後は、同じ二重 lock 下で journal から実結果を読み戻し
  （再実行はしない）、旧対か新対のどちらかに揃える。判定できない状態は
  `recovery_required` のまま、journal と backup を保持して止まる。
- 再起動後の読み戻しで journal が一つも見えない場合（状態のボリュームが未マウント
  など）、`/usr/local/bin/kanade` が無ければ「未着手」（`interrupted`）だが、CLI が
  あればこの実行が入れ替えたかを証明できないため `recovery_required` とする。
  状態ボリュームを戻してから journal と receipt を確認する。
- 巻き戻しは、交換で staging に退避された元の CLI（journal の device・inode・size・
  digest・mode・所有者と一致するもの）をそのまま交換し戻すため、空き容量を必要としない。
  一致しない場合だけ backup からコピーする。ディスクが一杯で journal の書込みが失われ
  ても、退避先の名前は `Swapping` の journal が既に説明する交換の両側のどちらかなので、
  再起動後の復旧が完全な対に揃える。
- 手作業の前に `flock <runtime lock>` の後 `flock <状態>/cli.install.lock` の順で両方を取る。
  `recovery_required`（frozen journal）の operator 解除手順は SPEC §2.13.6 の未了事項の
  ままで、この変更では定義しない。証拠（journal・backup・staging）を保存し、`backup/` を
  消さずに調査する。

### 未検証の範囲

実電源断、実 fleet ホスト、実 broker と実 key、Windows の magi gate 上の Unix 限定試験は
未検証。実機は [macOS での有効化](#macos-での有効化) の install と update の確認
（テスト鍵、macOS は `/private/var` の回避策あり）だけである。実 release Agent の e2e は
GitHub-hosted の使い捨て runner（Linux x86_64 / arm64、macOS arm64）だけで走る
（`.github/workflows/typed-deploy-production.yml`）。配置する CLI は offline 受入と
同じ公式リリース 2 本のピン（`linux_cli_acceptance_lifecycle_pins.json`、
`macos_cli_acceptance_pins.json`）で、release API とピンの size・SHA-256 を照合してから
使う（macOS 段でも C コンパイラは不要）。macOS 段の Agent のデータディレクトリは、実際の
導入と同じく `/var` の symlink を経由するパス（`/var/tmp` 配下。`/private/var` ではない）で
渡す。SIGKILL 後は runtime ディレクトリを消して
再起動を模し、lock ディレクトリの再作成を確認する。runner の `/usr/local` と
`/usr/local/bin` が root 所有でない、または group/other 書込み可能な場合は、管理された
ホストと同じ形に揃えてから実行し、その前後を証跡（`install-dirs.txt`、upload artifact）
に記録する。揃えるのは所有者を root にし group/other の書込みを外すことだけだが、
そのため **runner の未加工の layout そのものは試験していない**。何を変えたかは各 run の
`install-dirs.txt` に残る（変更しなかった directory は `->` のない行になる）。
観測した値: Linux x86_64 / arm64 の `ubuntu-24.04` 系 runner では `/usr/local/bin` が
root:root 0777 で、0755 にした（`/usr/local` は root:root 0755 のまま）。macOS arm64 の
`macos-15` runner では `/usr/local/bin` が uid 501（runner）:gid 80（admin）0775 で、root 所有の
0755 にした（`/usr/local` は root:wheel 0755 のまま）。どちらも未加工のままなら
`unsafe_install_dir` で拒否される layout である。

hosted job の実行記録: commit `8c9be536` で、Linux x86_64・Linux arm64・macOS arm64 の
3 段すべてが必須の 3 試験（install・update、`root:wheel` / `root:admin` の非管理 CLI の
拒否、SIGKILL 後の復旧）を 1 件も ignored にせず通過した
（[run 53017221957](https://github.com/kanadehq/kanade/actions/runs/53017221957)）。
macOS 段の `/usr/local/bin` は group `admin` のままで、Kanade 自身のファイルと directory が
`root:wheel` になることもこの run で確認している。この job は必須 check ではないため、
取り消された run も緑に見える。以後の変更では、該当 head で macOS 段が実際に通ったことを
確認してからこの記録を更新する。
再起動は runtime ディレクトリの削除で模しただけで、実機の再起動は未検証。

**macOS の `/usr/local/bin` が root 所有でない Mac は拒否される。** 例えば Intel 版
Homebrew の導入などで `/usr/local/bin`（または `/usr/local`）が利用者所有、または
group/other 書込み可能になっている Mac では、Agent は `unsafe_install_dir` で配置を
拒否し、directory には触れない（Apple Silicon の Homebrew は `/opt/homebrew` を使い、
`/usr/local/bin` を変えない）。この検査は緩めない。配置するには operator が
`/usr/local/bin` とその祖先を root 所有・group/other 書込みなしに戻す必要があり、
そこに他の package manager の管理物がある場合はその影響を先に確認する。

## 検証

| 範囲 | コマンド |
| --- | --- |
| Backend の調停（承認・失効・期限・共有・中断・容量・改ざん・確定ストア不変） | `cargo test -p kanade-backend --bin kanade-backend deployment_artifacts -- --include-ignored` |
| 同じ調停をメモリ上のストアで（broker 不要、応答喪失・公開失敗・チャンク書込み失敗の注入） | `cargo test -p kanade-backend --bin kanade-backend deployment_artifacts::tests::fake` |
| Agent が受け入れる ObjectInfo（拒否する形の列挙） | `cargo test -p kanade-shared --lib deployment_artifacts` |
| Agent の読取（installer 出力の ACL を使う実 broker） | `cargo test -p kanade-agent --bins -- native_install::acquire::source::nats:: --ignored` |
| Agent の取得とインストール（Linux / macOS、一時 root） | `cargo test -p kanade-agent --bins -- native_install::tests::acquisition::the_agent_installs_from_the_deployment_artifact_store --ignored` |
| typed コマンドの受信・ledger・crash 復旧（Linux / macOS） | `cargo test -p kanade-agent --bin kanade-agent -- typed_deploy` |
| 実 Agent プロセスによる署名済みコマンドの受信からインストールまで、および worker が保留点に着いて（取得と配置を終えて）から broker を止め、終端結果が未配送のまま Agent を再起動しても、再接続後に Accepted と終端結果が result id ごとに 1 件ずつだけ届き（at-least-once の重複は同一内容に限る）、配置は 1 回だけであること（Linux、debug build と一時 root） | `cargo test -p kanade-agent --test nats_role_conformance -- typed_deploy:: --ignored` |
| 実 release Agent（root）による本番 root への install・update・非管理ファイルの拒否・SIGKILL 後の復旧（使い捨て hosted runner のみ） | `.github/workflows/typed-deploy-production.yml`（`scripts/ci/typed_deploy_production.py`） |
| 本番 root の検証・lock・fault 注入（一時 layout） | `cargo test -p kanade-agent --bin kanade-agent -- native_install::production native_install::tests::linux::production_policy native_install::fs::tests native_install::txn::lock_tests` |
| broker 権限 | `cargo test -p kanade-agent --test nats_role_conformance deployment_artifact_acl_is_an_exact_one_grant_opt_in -- --ignored` |
| 配備スクリプト（publisher trust との独立性を両方向で含む） | `bash deploy/test-nats-auth-mode.sh`、`pwsh scripts/deploy/nats-users.Tests.ps1` |

broker を使うテストには、固定版 nats-server 2.14.3 が PATH 上に必要。
CI（`CI` が設定された環境）では
`KANADE_TEST_DEPLOYMENT_ARTIFACT_ACL_FIXTURES` を必須とする。値には、配備スクリプトが
出力した `deployment-{default,enabled,redeployed,disabled}.conf` の
ディレクトリを指定する。
