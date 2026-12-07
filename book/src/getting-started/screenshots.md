# Screenshots

What the operator console looks like in use. Every image on this page was
captured from the demo stack (`cargo make demo`), which serves an invented
248-PC fleet from a mock backend — no NATS, no agents, no real hosts. Names,
hostnames and sign-in accounts are fiction; nothing here came from a
deployment.

Desktop captures are 1440×900, mobile 390×901.

The console is shown in English here; the Japanese edition of this page has
the same shots with the interface in Japanese. The *data* stays Japanese in
both, because the fixture is a Japanese company — widget titles, group names
and check descriptions are operator-authored, so they are whatever the
operator wrote, not something the interface translates.

## The fleet at a glance

The dashboard opens on the numbers an operator checks first: how many agents
are reporting, how many have gone quiet, whether the broker's streams are
within their limits, and how many job runs failed in the last day. Each figure
links through to the page that explains it.

![Dashboard](../images/screenshots/dashboard-light-en.jpg)

The pinned widgets below are operator-defined — they come from the same
analytics views you can build yourself, pinned to the dashboard from the
Analytics page.

## Agents

Liveness only: who is online, on which agent version, and when each host last
checked in. Detail belongs to Inventory; this page answers "is it there".

![Agents](../images/screenshots/agents-light-en.jpg)

The columns are yours to choose — the shot above hides the ones this fleet
does not need, which is what the columns picker is for.

Each row's actions menu has two separate execution destinations, subject to
page access: **open Run screen** (Japanese: **実行画面を開く**) opens the ad-hoc Run
screen at `/run?pc=<encoded pc_id>` with that agent selected; **run job**
(**ジョブを実行**) opens the registered-job Command screen at `/exec?pc=…`.
Opening either screen sends no command. You can change the target before
submitting; execution still requires the operator role and confirmation.

### One host

Opening a row gives that machine's own numbers: CPU, memory, disk and network
sampled by the agent, over a window you pick. The agent measures itself too,
so the chart can answer "was it the machine, or was it us".

![One agent's host performance](../images/screenshots/agent-detail-perf-light-en.jpg)

### Whatever else you know about it

A machine reports what it can see about itself; it cannot know whose desk it
is on or which cost centre pays for it. So every host carries a free-form
key/value card an operator can edit — primary user, email, department, site,
asset tag, a note about why this one is special.

![Operator-attached metadata](../images/screenshots/agent-detail-meta-light-en.jpg)

These are ordinary fields, not a fixed schema, and they are writable through
the API — which is how a directory-sync job keeps `display_name` and
`department` current without anyone typing them. Once set, they are columns
you can show and search on across the fleet.

The writes go through the backend API (`kanade meta set` / `rm` / `clear`, or
the per-key endpoint behind them), so they are authenticated, role-checked
(operator or above) and audited. A directory-sync job that calls
`kanade meta set` therefore needs a `KANADE_AUTH_TOKEN` even when it runs on
the backend host; it touches only its own keys, so hand-entered ones survive.

### Watching the screen

Sometimes the only way to understand a report is to look. From the host's own
page an operator can open its screen and watch it live.

![Remote view](../images/screenshots/remote-light-en.jpg)

Nothing listens on the endpoint for this. The agent already holds one
outbound connection, and the session rides it — so a PC behind NAT, on a
branch-office line, or on someone's home wifi is reachable on exactly the
same terms as one on the desk next door, with no inbound path opened to it.
The header reports the desktop size and the tile count, because a session
that has stopped updating should be distinguishable from one showing a
screen that simply isn't changing.

*The desktop above is synthetic — it is drawn by the demo stack, not
captured from a machine.*

## Inventory

Whatever your manifests collect. The probes are operator-authored PowerShell
tagged `inventory:` in a YAML job, so the columns reflect what you decided to
gather, not a fixed schema. Clicking a row opens that PC's full facts.

![Inventory](../images/screenshots/inventory-light-en.jpg)

Clicking through gives every fact that PC reported, one card per probe:

![One PC's facts](../images/screenshots/inventory-pc-light-en.jpg)

### What changed, and when

Each fact card has a History tab. Inventory is not only a snapshot — every
run is diffed against the last one, so an installed application carries its
own timeline: when it appeared, every version it moved through, and when it
went away.

![Inventory history](../images/screenshots/inventory-history-all-light-en.jpg)

Nothing here was configured to be tracked. The probe reports a list of
installed applications; the added / removed / changed rows fall out of
comparing consecutive runs.

## Compliance

Fleet-wide status for every health check, grouped per check with its own
counts. A check is just a job carrying a `check:` hint, so adding one is
writing a manifest — there is no hard-coded list of things kanade knows how to
verify.

![Compliance](../images/screenshots/compliance-light-en.jpg)

The detail column is the point: it says *why* a host is unhappy, in that
host's own terms.

### Support deadlines

The same mechanism, pointed at dates rather than settings. This check reads
each host's OS build, looks its end-of-life date up, and reports it as fail,
warn or ok against how far out that date is — so a build that is fine today
starts warning on its own, months before anyone would have thought to ask.

![OS end-of-life](../images/screenshots/compliance-os-eol-light-en.jpg)

## Uptime and activity

Power, session, sleep and active intervals reconstructed from Windows event
log entries, one lane per kind. A blank lane means no event of that kind in
the window — the machine was off, or idle.

![Events](../images/screenshots/events-light-en.jpg)

## Analytics

Aggregations over whatever your jobs emit. App-usage, browsing history and
inventory facts are shown here; the widgets are defined in YAML and can be
pinned to the dashboard.

![Analytics](../images/screenshots/analytics-light-en.jpg)

The tabs are not a fixed set of reports — each one is a `dashboard:` name
some manifest declared, so a new tab appears by writing a widget that claims
it. These two came with the fixture:

![Analytics — inventory](../images/screenshots/analytics-inventory-light-en.jpg)

![Analytics — browsing history](../images/screenshots/analytics-web-history-light-en.jpg)

## Groups

Declared fleet groups. A dynamic group carries a query the backend
re-evaluates on a schedule, so membership follows the fleet as metadata
changes — stamp `site` and `department` onto an agent once, and a PC that
moves office lands in the right groups by itself. A static group carries a
literal member list, for membership no query can express.

![Groups](../images/screenshots/groups-light-en.jpg)

## Notifications

Send a notice to the Client App and track who confirmed it. Bodies are
Markdown — headings, lists, tables, links — so a fleet-wide notice can be a
document rather than a paragraph.

![Notifications](../images/screenshots/notifications-light-en.jpg)

### Who confirmed, and who took it back

Opening a notice tracks it per recipient, against the person who was signed
in on that machine. Three states, not two: confirmed, still outstanding, and
**withdrawn** — someone who confirmed and then took it back. A withdrawn row
keeps both times, so "everyone has read it" cannot quietly become true again
after the fact.

![Notification audience](../images/screenshots/notification-detail-audience-light-en.jpg)

## Jobs

The manifests themselves, grouped by tag. Everything kanade runs on an
endpoint is one of these.

![Jobs](../images/screenshots/jobs-light-en.jpg)

### The manifest itself

Opening one shows the YAML an operator wrote, not a form generated from it.
Comments and block-scalar indentation survive the round trip, because the
source is stored verbatim rather than re-serialised from a parsed object —
so the file you get back is the file you saved. The editor knows the schema:
hovering a field name shows what it does.

![A job manifest](../images/screenshots/jobs-yaml-light-en.jpg)

A manifest kept in Git opens read-only instead, pointing at the path in the
repository — the SPA will not let an edit here diverge from the source of
truth.

### One run

Every dispatch keeps its own result: the exit code, the ids that tie it back
to the job and the request, and the output exactly as the host produced it.
A failure is worth more than a red badge — this one carries the PowerShell
error that caused it.

![A single run](../images/screenshots/activity-detail-light-en.jpg)

## Audit

Every dispatch and every operator action, with the payload behind each one.
Filterable by actor, action, target, and a text search into the payload
itself.

![Audit](../images/screenshots/audit-light-en.jpg)

## Accounts

Operator accounts and their page access. Three states are visible at once
here, because they are easy to confuse: unrestricted, a per-account
allow-list, and a shared permission group — where the group governs and the
account's own list, if any, no longer applies.

![Accounts](../images/screenshots/accounts-light-en.jpg)

### Your own account

Two-factor auth and the password sit on one self-service page, so an operator
sets both up without an administrator in the loop. Enrolment is ordinary
TOTP — scan the code with any authenticator, or type the setup key in by
hand. The candidate secret is only stored once a live code confirms it, so an
abandoned enrolment leaves the account exactly as it was.

![Two-factor enrolment](../images/screenshots/account-mfa-enroll-light-en.jpg)

## JetStream

The broker's own health: every stream, KV bucket and object store the backend
bootstraps, with usage against its limit.

![JetStream](../images/screenshots/jetstream-light-en.jpg)

## Activity の履歴検索 API

`GET /api/results` は従来どおり結果の JSON 配列を返します（#1666）。
`pc_id`、`job_id`、`exec_id`、`stdout`、`stderr` は正規表現です。
アンカーのない `PC001` は `PC0010` にも一致します。識別子の完全一致を
指定する場合は `^PC001$` を使い、識別子中の正規表現メタ文字をエスケープ
してください。安全に完全一致と判定できる識別子のパターンだけが SQL の
等価条件へ変換されます。出力の正規表現は出力全体に適用されます。

`since` と `until` は RFC 3339 形式で指定する `started_at` の包含下限・上限です。
省略した側には時刻制限がありません。`since` が `until` より後、年が
0〜9999 の範囲外、不正な日時、不正なカーソルは HTTP 400 になります。
`limit` は返却件数で、既定値は 50、指定可能範囲は 1〜1000 です。

一般の正規表現検索は1リクエストにつき最大10,000行、`stdout` または
`stderr` の検索では最大1,000行を調べます。この上限は保持履歴の検索可能範囲
を意味しません。次のレスポンスヘッダーで継続の要否を判定します。

| ヘッダー | 意味 |
|---|---|
| `X-Results-Scanned` | 今回調べた候補行数 |
| `X-Results-Stop-Reason` | `limit_reached`: 返却件数に到達、`scan_limit_reached`: 走査上限に到達、`end_of_range`: 指定範囲を走査し終えた |
| `X-Results-Next-Cursor` | 古い履歴が残る場合に返す継続トークン |

配列が空でも `scan_limit_reached` なら、まだ一致が残っている可能性があります。
次のリクエストは検索条件と時刻境界を保ち、`cursor` にトークンを渡します。
カーソルは検索条件に紐づくため、条件を変える場合は破棄してください。
順序は `started_at DESC, result_id DESC` で、同時刻の行も継続できます。
`end_of_range` が示す完了は指定範囲に対するもので、保持履歴全体とは限りません。

Activity の「Search older history」で継続し、「Previous window」で戻れます。
「Back to newest」は検索を最初からやり直します。期間プリセットの下限は
ページ間で固定され、フィルター変更や検索のやり直しで再設定されます。

## Dark theme

The console follows the operating system by default, and can be pinned to
light or dark per browser.

| | |
|---|---|
| ![Dashboard, dark](../images/screenshots/dashboard-dark-en.jpg) | ![Agents, dark](../images/screenshots/agents-dark-en.jpg) |
| ![Compliance, dark](../images/screenshots/compliance-dark-en.jpg) | ![Uptime, dark](../images/screenshots/events-dark-en.jpg) |

## On a phone

Below 1024px a data table stops being a table: each row becomes a card and
every value carries its column name. No horizontal scrolling, no pinch-zoom
to read a cell.

| | | |
|---|---|---|
| ![Dashboard on a phone](../images/screenshots/dashboard-mobile-en.jpg) | ![Agents on a phone](../images/screenshots/agents-mobile-en.jpg) | ![Compliance on a phone](../images/screenshots/compliance-mobile-en.jpg) |

## The Client App

The half that lands on the end user's desk. It is a small tray application
on the PC itself — the health tab they check, the jobs they can run without
raising a ticket, and the notice they have to confirm. It talks to the agent
over a named pipe on the same machine; it never reaches the backend directly.

These are shown at 880×560, the app's own window size, and in Japanese only:
the Client App has no i18n layer — its strings are written into the source —
so an English edition of these shots does not exist to capture.

Opening on the two things the user is being asked to look at:

![Client App home](../images/screenshots/client-home.jpg)

### Device health

The same checks the operator sees on the Compliance page, from the other
side. A warning carries the operator's own explanation and the remedy, so
the first move is not "open a ticket".

![Device health](../images/screenshots/client-health.jpg)

### Notices

Sent from the Notifications page, tracked back to who confirmed. Expanding
one renders the Markdown the operator wrote — headings, a numbered
procedure, a table, a quote, a link:

![Notification list](../images/screenshots/client-notifications.jpg)

![Notification, expanded](../images/screenshots/client-notification-detail.jpg)

### Self-service

Jobs an operator has published to the user, grouped by category. Each is an
ordinary manifest; what makes it appear here is the operator deciding it
should.

| | |
|---|---|
| ![Updates](../images/screenshots/client-updates.jpg) | ![Troubleshooting](../images/screenshots/client-troubleshoot.jpg) |

A job can ask before it runs — `confirm:` in the manifest, with the
operator's own wording — and the run streams its output as it goes, rather
than appearing complete after a silence:

| | |
|---|---|
| ![Confirmation](../images/screenshots/client-confirm.jpg) | ![A run in progress](../images/screenshots/client-running.jpg) |

The catalog is the same mechanism pointed at installs:

![Catalog](../images/screenshots/client-catalog.jpg)

## Running it yourself

```sh
cargo make demo         # the operator console
cargo make demo-client  # the Client App
```

Then open <http://localhost:5173> and sign in with any username and password.
Nothing else needs to be running. See
`crates/kanade-backend/web/demo/README.md` for what the mock covers and how to
add to it.
