# package manifest（`package.manifest.json` v2）

`kanade_shared::package_manifest` は、1 つの artifact を記述する正規形 JSON
文書を定義する。`kanade app create-manifest` / `verify-artifact` はその作成と
ローカル検証を行う。manifest 自体は署名を持たない。

## 権限の根拠

manifest の権限は、正確な bytes の SHA-256 だけに由来する。Backend が署名した
deployment command が artifact の SHA-256・byte 数とともに manifest の SHA-256 を
名指しし、Agent はその 3 つすべてが一致したものだけをインストールする。
manifest を書き換えれば digest が変わり、command と一致しなくなる。
`verify-artifact` の成功は、manifest が正規形であり、期待した identity と手元の
artifact bytes を記述していることだけを示す。deploy の承認や install 権限ではない。

## 正規形

全 field が必須で、固定順序の compact UTF-8 JSON のみを受理する。ファイル末尾の
LF は 1 個だけ付けても省略してもよい（作成時は常に 1 個付ける）。それ以外の差異
（空白、field 順序、escape の別表記、CRLF、複数の LF）はすべて拒否する。
null・未知 field・重複 field（入れ子を含む）・欠落・不正／途中までの JSON・
末尾データも拒否する。digest は受け取った bytes そのもの（末尾 LF の有無を含む）に
対して計算する。これは汎用 JSON 正規化規格ではなく、形式を変えるときは
`manifest_version` を上げる契約である。

field の順序と構造は以下のとおり（値は例示）。

```json
{"manifest_version":"2.0","identity":{"role":"cli","version":"1.2.3","os":"macos","arch":"aarch64","distro_abi":"darwin","format":"tar_gz"},"package_id":"com.kanade.cli","min_os_version":"14.0","required_agent_capabilities":["a_cap","b_cap"],"sha256":"2e547448dcd0f2fcd9dbc386d33f1553369883451898177559bcf3e3b1083d16","size_bytes":13}
```

| field | 内容 |
| --- | --- |
| `manifest_version` | `"2.0"` のみ。それ以外は `UnsupportedVersion` |
| `identity` | 既存 `ArtifactIdentity` の全 6 field。正規 SemVer と対応 platform を検証 |
| `package_id` | `[a-z0-9]` で始まる `[a-z0-9._-]` の 1–128 byte |
| `min_os_version` | 1–4 個のドット区切り十進数（各 1–9 桁） |
| `required_agent_capabilities` | 各 1–64 byte の `[a-z0-9_]`、最大 32 件、重複のない厳密昇順。空配列可 |
| `sha256` | artifact の SHA-256（lowercase hex 64 桁） |
| `size_bytes` | artifact の byte 数（1 以上。空 artifact は拒否） |

`verify` は解析後、期待する完全な identity、観測した artifact の SHA-256 と
byte 数を照合する。不一致はそれぞれ `IdentityMismatch` / `DigestMismatch` /
`SizeMismatch` になる。platform・数値比較の OS 下限・必要 capability の判定は
`kanade_shared::package_admission` が行う。

## CLI（ローカル専用、`kanade app`）

`identity.json` は `publish-artifact` と同じ明示 `ArtifactIdentity` JSON。

```sh
kanade app create-manifest --identity identity.json --package-id com.kanade.cli \
  --min-os-version 14.0 --capability a_cap --capability b_cap \
  --out package.manifest.json package.tar.gz
kanade app verify-artifact --identity identity.json package.manifest.json package.tar.gz
```

* `create-manifest` は artifact をストリームでハッシュし、正規形 bytes を書き出して
  `manifest sha256: <hex>` を表示する。capability は CLI がソートする（重複は拒否）。
  `--out` は排他的 create で既存ファイルを上書きせず、書込失敗時は不完全な出力の
  削除を試みる。
* `verify-artifact` は成功時に `VERIFIED (manifest describes this artifact and identity)`、
  manifest の SHA-256、package_id、min_os_version、capability、size_bytes を表示する。
* どちらも backend・NATS・Object Store・自動更新確認を使わない。
* 終了コード: 0 は成功、1 は I/O・入力内容・検証失敗、2 は clap 引数不備
  （`--min-os-version` の欠落など）。

manifest 付きの publication は backend-exclusive な
[`/api/app-artifacts`](app-artifacts.md) に `metadata → manifest → file` の
multipart で登録する。Backend は同じ検証を行い、manifest 原文とその SHA-256 を
成果物と同一の確定レコードに保存する。manifest なしで登録した成果物は
deploy に使えない。

## テスト

| 検証対象 | テスト（モジュール） |
| --- | --- |
| 正規形 bytes、末尾 LF の任意性、別表記・不正 JSON・未知 version の拒否 | `package_manifest` |
| 作成した bytes の固定、上書き拒否、必須引数 | `create_writes_the_canonical_v2_manifest_and_verify_accepts_it`, `create_refuses_to_overwrite_and_requires_min_os_version` (`app_manifest_cli`) |
| 別 identity、artifact digest／size の不一致 | `wrong_identity_artifact_digest_or_size_is_rejected` (`app_manifest_cli`) |
| 複数 chunk の先頭・境界・末尾の改変、空ファイル | `streamed_artifact_tampering_and_empty_files_are_rejected` (`app_manifest_cli`) |
| 非正規形・不正・改ざん manifest | `non_canonical_malformed_and_tampered_manifests_are_rejected` (`app_manifest_cli`) |
| platform・OS 下限・capability | `package_admission` |
