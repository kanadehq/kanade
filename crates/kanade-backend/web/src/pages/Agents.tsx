import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Activity, AlertTriangle, CalendarClock, ChevronDown, Download, History, Loader2, MonitorPlay, Play, Plus, ScrollText, Server, Settings2, Terminal, Trash2, Upload, Users, X } from 'lucide-react';
import { useEffect, useMemo, useState, type ChangeEvent } from 'react';
import { Trans, useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router-dom';
import { toast } from 'sonner';

import { ErrorCard } from '@/components/ErrorCard';
import { CredentialBadge } from '@/components/CredentialBadge';
import { SigningBadge } from '@/components/SigningBadge';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { useConfirm } from '@/components/ui/confirm-dialog';
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { JsonOutput } from '@/components/ui/json-output';
import { Select } from '@/components/ui/select';
import type { ServerSortFilter, SortState, TableQueryState } from '@/components/ui/table-sortfilter';
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow, useTableColumns } from '@/components/ui/table';
import { apiFetch, apiFetchPaged, formatError } from '@/lib/api';
import { useAuth } from '@/lib/auth';
import { EMPTY_TABLE_STATE, encodeTableState, parseTableState, tableUrl, useInventoryTable } from '@/lib/inventoryTable';
import { credentialState, credentialUser } from '@/lib/credential';
import { downloadCsv, parseCsv } from '@/lib/csv';
import { useDebouncedValue } from '@/lib/hooks';
import { signingState, type BackendSigningKey } from '@/lib/signing';
import type { AgentGroups, AgentMeta, AgentRow, EffectiveConfigResponse, Heartbeat, MetaEntry } from '@/lib/types';
import { cn, fmtIsoLocal, isAgentOnline, unresolvedQuarantine } from '@/lib/utils';

// #495: server-side page size. The endpoint supports q/limit/offset;
// 50 rows keeps the polled payload and the rendered DOM bounded
// regardless of fleet size (the page previously rendered the whole
// fleet every 30 s tick).
const PAGE_SIZE = 50;
// Same debounce the other list pages use for typed filters.
const FILTER_DEBOUNCE_MS = 300;
// #1061: metadata filter operators (mirror the backend allow-list). The
// value-less ops (present / blank / absent) hide the value input.
type MetaOp = 'contains' | 'eq' | 'neq' | 'starts' | 'empty' | 'set' | 'absent';
const META_OPS: MetaOp[] = ['contains', 'eq', 'neq', 'starts', 'empty', 'set', 'absent'];
const OPS_WITH_VALUE: MetaOp[] = ['contains', 'eq', 'neq', 'starts'];
// One metadata condition row. `id` is a stable React key only.
type MetaCond = { id: string; key: string; op: MetaOp; value: string };

// A unique-enough id for a React key. `crypto.randomUUID` only exists in
// secure contexts (HTTPS / localhost); kanade is frequently served over
// plain HTTP on internal networks, where calling it throws — so fall back
// to a random string (it's only ever a render key).
function newId(): string {
  return typeof crypto !== 'undefined' && crypto.randomUUID
    ? crypto.randomUUID()
    : Math.random().toString(36).slice(2);
}

// #1061 URL state: parse the repeated `meta.<key>.<op>=<value>` params back
// into condition rows. The param name is split on its LAST `.` (op is a
// fixed token; the key may itself contain dots), mirroring the backend.
function parseConditionsFromParams(sp: URLSearchParams): MetaCond[] {
  const out: MetaCond[] = [];
  for (const [k, v] of sp.entries()) {
    if (!k.startsWith('meta.')) continue;
    const rest = k.slice('meta.'.length);
    const idx = rest.lastIndexOf('.');
    if (idx <= 0) continue;
    const key = rest.slice(0, idx);
    const op = rest.slice(idx + 1);
    if (!(META_OPS as string[]).includes(op)) continue;
    out.push({ id: newId(), key, op: op as MetaOp, value: v });
  }
  return out;
}

/** Set a URL param when the value is non-empty, else remove it. */
function setOrDelete(p: URLSearchParams, key: string, value: string) {
  if (value) p.set(key, value);
  else p.delete(key);
}

/** The `meta.<key>.<op>` query-param NAME for a condition (raw; callers
 *  encode as needed). Single source of truth for the naming, shared by the
 *  query builder and the URL sync so they can't drift. */
function metaParamName(c: MetaCond): string {
  return `meta.${c.key.trim()}.${c.op}`;
}

// #1061: the `?sort=` URL token for each sortable column. The table state
// keys columns by id; the URL keeps the original tokens so bookmarks work.
// Metadata columns use `meta:<key>` for both.
const SORT_TOKENS: Record<string, string> = {
  status: 'status',
  pcId: 'pc_id',
  os: 'os_family',
  agent: 'agent_version',
  lastHeartbeat: 'last_heartbeat',
  lastLogon: 'last_logon_user',
  credential: 'credential',
  cpu: 'cpu',
  rss: 'rss',
};

/** `?sort=&dir=` → sort state. An unknown token (stale or hand-edited URL)
 *  reads as no sort rather than pushing a bogus sort into the first request. */
function sortFromUrl(raw: string | null, dir: string | null): SortState | null {
  if (!raw) return null;
  const d = dir === 'desc' ? 'desc' : 'asc';
  if (raw.startsWith('meta:') && raw.length > 'meta:'.length) return { id: raw, dir: d };
  const id = Object.entries(SORT_TOKENS).find(([, token]) => token === raw)?.[0]
    ?? (raw === 'os' || raw === 'agent' ? raw : null);
  return id ? { id, dir: d } : null;
}

const LEGACY_FILTERS = { q: 'pcId', user: 'lastLogon', version: 'agent' } as const;
type LegacyFilters = Partial<Record<keyof typeof LEGACY_FILTERS, string>>;

/** Legacy regex bookmarks are displayed in the column controls. Once that
 * column is edited, its new contains/checklist filter replaces the regex. */
function legacyFiltersFromUrl(p: URLSearchParams): LegacyFilters {
  const filters = parseTableState(p.get('cf')).filters;
  return Object.fromEntries(Object.entries(LEGACY_FILTERS)
    .filter(([param, id]) => p.get(param)?.trim() && !filters[id])
    .map(([param]) => [param, p.get(param)!]));
}

/** Sort + column filters from the URL (`?sort=&dir=` and `?cf=`). */
function tableStateFromUrl(p: URLSearchParams): TableQueryState {
  const filters = { ...parseTableState(p.get('cf')).filters };
  for (const [param, value] of Object.entries(legacyFiltersFromUrl(p))) {
    filters[LEGACY_FILTERS[param as keyof LegacyFilters]] = { contains: value };
  }
  return { sort: sortFromUrl(p.get('sort'), p.get('dir')), filters };
}

function sameTableState(a: TableQueryState, b: TableQueryState): boolean {
  return encodeTableState(a) === encodeTableState(b);
}

// Liveness filter for the list, shared with the URL `?status=` param
// so the Dashboard's fleet-health tiles can deep-link straight to the
// offline hosts ("2 / 4 — which 2?"). `all` is the default / no-param
// state.
type StatusFilter = 'all' | 'online' | 'offline';

function parseStatusFilter(raw: string | null): StatusFilter {
  return raw === 'online' || raw === 'offline' ? raw : 'all';
}

type ActionResult = {
  pc_id: string;
  action: string;
  value: unknown;
};

/** v0.37 Part 2: per-cell formatters for the perf columns. Null
 *  values render as em-dash so pre-0.37 agents (which don't carry
 *  the fields) leave the column visibly blank rather than `0`. */
function fmtPct(v: number | null): string {
  if (v === null || v === undefined || !Number.isFinite(v)) return '—';
  return `${v.toFixed(1)}%`;
}

function fmtBytes(v: number | null): string {
  if (v === null || v === undefined || !Number.isFinite(v) || v < 0) return '—';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0;
  let n = v;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  return `${n < 10 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}

// CSV export (棚卸: a snapshot of exactly what the table is showing, over
// every filter-matching row rather than just the current page). `pad2` +
// `exportFilename` give the file a sortable, human-readable name; the
// timestamp is the browser's local time, matching every other timestamp
// on this page.
function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

function exportFilename(now: Date): string {
  return (
    `agents_${now.getFullYear()}${pad2(now.getMonth() + 1)}${pad2(now.getDate())}` +
    `_${pad2(now.getHours())}${pad2(now.getMinutes())}.csv`
  );
}

/** The `lastLogon` column's cell as one CSV field, matching the two-line
 *  display/login-name cell it mirrors: both present → "display (login)",
 *  otherwise whichever exists, else an em-dash. */
function lastLogonCsv(a: AgentRow): string {
  const dn = a.last_logon_display_name;
  const u = a.last_logon_user;
  if (!dn && !u) return '—';
  return dn && u ? `${dn} (${u})` : (dn || u)!;
}

// #csv-import: the per-PC attribute PUT (`AgentMetaCard`, PUT
// /api/agents/{pc_id}/meta) replaces the whole entry set, so importing a
// CSV that only lists SOME keys must merge rather than overwrite — a CSV
// exported for a `department` audit must not wipe out `note` on every row.
// One change per (pc_id, key) touched by the CSV header; a key absent from
// the header is never looked at. An empty CSV cell deletes the key instead
// of merely blanking it, matching what an operator means by "clear this
// cell" in the export/re-import round trip.
type ImportChangeKind = 'add' | 'update' | 'remove';
type ImportChange = {
  key: string;
  kind: ImportChangeKind;
  oldValue?: string;
  newValue?: string;
};
// One CSV data row after parsing: `values` holds only the header's
// attribute keys (never a key the CSV doesn't mention), `known` says
// whether the pc_id exists in the current fleet (a typo'd pc_id would
// otherwise silently create a KV entry nothing ever reads), and `changes`
// is an ESTIMATE from the fleet snapshot fetched at file-select time —
// good enough to show the operator what's about to happen, but the actual
// run re-fetches each PC's live attributes right before merging so a
// change made by someone else between preview and "run" isn't clobbered.
type ImportRow = {
  pcId: string;
  known: boolean;
  values: Record<string, string>;
  changes: ImportChange[];
};
type ImportPhase = 'loading' | 'preview' | 'running' | 'done';
type ImportProgress = { done: number; total: number };
type ImportRunResult = { success: number; failed: { pcId: string; error: string }[] };
type ImportState = {
  phase: ImportPhase;
  rows: ImportRow[];
  progress?: ImportProgress;
  result?: ImportRunResult;
};

/** Diff `values` (the CSV row's header-key → cell map) against a PC's
 *  current entries. Only keys the CSV header mentions are considered — an
 *  existing key never in the header can't appear here in any kind. */
function diffMeta(current: MetaEntry[], values: Record<string, string>): ImportChange[] {
  const currentMap = new Map(current.map((e) => [e.key, e.value]));
  const changes: ImportChange[] = [];
  for (const [key, newValue] of Object.entries(values)) {
    const had = currentMap.has(key);
    const oldValue = currentMap.get(key);
    if (newValue === '') {
      if (had) changes.push({ key, kind: 'remove', oldValue });
    } else if (!had) {
      changes.push({ key, kind: 'add', newValue });
    } else if (oldValue !== newValue) {
      changes.push({ key, kind: 'update', oldValue, newValue });
    }
  }
  return changes;
}

/** Apply `values` onto `current`, returning the full entry set the PUT
 *  should carry — the merge half of the "full-replace API, partial-update
 *  semantics" trick. A blank CSV cell deletes the key; anything else
 *  upserts it. Keys the CSV header never mentions pass through untouched. */
function mergeMeta(current: MetaEntry[], values: Record<string, string>): MetaEntry[] {
  const currentMap = new Map(current.map((e) => [e.key, e.value]));
  for (const [key, newValue] of Object.entries(values)) {
    if (newValue === '') currentMap.delete(key);
    else currentMap.set(key, newValue);
  }
  return Array.from(currentMap.entries()).map(([key, value]) => ({ key, value }));
}

// Small worker-pool runner rather than `Promise.all(items.map(...))`: a
// fleet-wide import is a GET+PUT pair per row, and firing hundreds/thousands
// of those at once would either flood the backend or hit the browser's
// per-origin connection cap and serialise anyway with no progress feedback
// in between. `onDone` fires after each item so the caller can update a
// progress counter incrementally instead of only at the very end.
async function runWithConcurrency<T>(
  items: T[],
  limit: number,
  worker: (item: T) => Promise<void>,
  onDone: () => void,
): Promise<void> {
  let idx = 0;
  const lane = async () => {
    while (idx < items.length) {
      const item = items[idx++];
      try {
        await worker(item);
      } finally {
        onDone();
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, lane));
}

// Bounds how many GET+PUT pairs run at once during an import — small enough
// not to overwhelm the backend or a modest agent host, large enough that a
// several-hundred-row CSV doesn't crawl at one row per round-trip.
const IMPORT_CONCURRENCY = 8;

export function Agents() {
  const { t } = useTranslation('agents');
  const queryClient = useQueryClient();
  const confirm = useConfirm();
  const { hasRole, canSee } = useAuth();
  const canOperate = hasRole('operator');
  const [searchParams, setSearchParams] = useSearchParams();
  // #1061: seed the whole filter + sort state from the URL once on mount
  // so a shared / bookmarked search reproduces exactly (mirrors the
  // Inventory search, #1049). After mount a debounced effect writes the
  // state back to the URL, one-way (state → URL).
  const [legacyFilters, setLegacyFilters] = useState(() => legacyFiltersFromUrl(searchParams));
  const [offset, setOffset] = useState(0);
  // #1061: metadata conditions — [key][op][value] rows, AND'd. Debounced
  // as a whole so typing a value doesn't fire a request per keystroke.
  const [conditions, setConditions] = useState<MetaCond[]>(() =>
    parseConditionsFromParams(searchParams),
  );
  const dConditions = useDebouncedValue(conditions, FILTER_DEBOUNCE_MS);
  // #1061: global attribute search — matches ANY metadata value.
  const [metaAny, setMetaAny] = useState(() => searchParams.get('meta_any') ?? '');
  const dMetaAny = useDebouncedValue(metaAny, FILTER_DEBOUNCE_MS);
  // Column sort + per-column filters. One state, owned here and applied by
  // the server to every agent (not just the visible page): the shared Table
  // renders the header controls, this page sends the state as `table=`.
  // No sort ⇒ backend default (updated_at desc).
  const [tableState, setTableState] = useState<TableQueryState>(() => tableStateFromUrl(searchParams));
  // Distinct agent_meta keys across the fleet — drives the column picker
  // and the attribute-search key dropdown. Empty ⇒ no metadata anywhere,
  // so the controls stay hidden.
  const metaKeys = useQuery({
    queryKey: ['agent-meta-keys'],
    queryFn: () => apiFetch<string[]>('/api/agents/meta-keys'),
  }).data ?? [];
  // #1260: the key this backend actually signs with, so the signing column can
  // CHECK what each agent reports instead of only repeating it. `undefined`
  // while loading, or when the backend is not signing — `signingState` treats
  // both as "no expected value" and abstains rather than guessing, which is
  // exactly the behaviour the column had before this existed.
  const backendKey = useQuery({
    queryKey: ['command-signing'],
    queryFn: () => apiFetch<BackendSigningKey>('/api/command-signing'),
    staleTime: Infinity,
  }).data;

  // #1061 condition-row editing.
  const addCond = () =>
    setConditions((c) => [
      ...c,
      { id: newId(), key: metaKeys[0] ?? '', op: 'contains', value: '' },
    ]);
  const removeCond = (id: string) => setConditions((c) => c.filter((x) => x.id !== id));
  const updateCond = (id: string, patch: Partial<MetaCond>) =>
    setConditions((c) => c.map((x) => (x.id === id ? { ...x, ...patch } : x)));
  // Serialise the (debounced) conditions to `&meta.<key>.<op>=<value>`
  // params. A row is sent only when it has a key and, for value-ops, a
  // value — an incomplete row shouldn't narrow the fleet to nothing.
  // The complete rows worth sending — a row needs a key and, for value
  // ops, a value. Shared by the query builder and the URL sync so the two
  // can never disagree about which rows are active. Memoised so it's a
  // stable dep for the URL-sync effect (a fresh filter() each render would
  // fire it every render).
  const activeConditions = useMemo(
    () =>
      dConditions.filter((c) => c.key.trim() && (!OPS_WITH_VALUE.includes(c.op) || c.value.trim())),
    [dConditions],
  );
  const condParams = activeConditions
    .map((c) => `&${encodeURIComponent(metaParamName(c))}=${encodeURIComponent(c.value.trim())}`)
    .join('');

  // #1061: mirror the debounced filter + sort state into the URL (one-way:
  // state → URL, `replace`). Uses the DEBOUNCED values so a fast typist
  // can't exceed Safari's replaceState rate limit. Only touches its own
  // keys — `status` / `quarantined` are preserved (managed by their own
  // setters below), so a Rollout `?quarantined=` deep link survives.
  useEffect(() => {
    setSearchParams(
      (prev) => {
        const p = new URLSearchParams(prev);
        const urlFilters = { ...tableState.filters };
        for (const param of Object.keys(LEGACY_FILTERS) as (keyof LegacyFilters)[]) {
          setOrDelete(p, param, legacyFilters[param] ?? '');
          if (legacyFilters[param]) delete urlFilters[LEGACY_FILTERS[param]];
        }
        setOrDelete(p, 'meta_any', dMetaAny);
        const sortToken = tableState.sort
          ? (tableState.sort.id.startsWith('meta:') ? tableState.sort.id : SORT_TOKENS[tableState.sort.id])
          : '';
        setOrDelete(p, 'sort', sortToken ?? '');
        if (sortToken) p.set('dir', tableState.sort!.dir);
        else p.delete('dir');
        setOrDelete(
          p,
          'cf',
          Object.keys(urlFilters).length
            ? encodeTableState({ sort: null, filters: urlFilters })
            : '',
        );
        // Replace every meta.<key>.<op> param with the current conditions.
        for (const key of Array.from(p.keys())) {
          if (key.startsWith('meta.')) p.delete(key);
        }
        for (const c of activeConditions) {
          p.append(metaParamName(c), c.value.trim());
        }
        return p;
      },
      { replace: true },
    );
  }, [legacyFilters, dMetaAny, tableState, activeConditions, setSearchParams]);
  // #1061: sync URL → local state for navigation that changes the query
  // externally — browser back/forward, a sidebar link back to `/agents`
  // (which clears the params), or a deep link opened while already mounted.
  // Guarded against the state → URL effect above: each field only updates
  // when the URL differs from the value that effect would have WRITTEN (the
  // debounced text, the immediate sort). That both prevents clobbering a
  // mid-type and stops the two effects ping-ponging. Depends only on
  // `searchParams` so it runs on URL changes, reading the latest debounced
  // values from the render closure.
  useEffect(() => {
    const legacy = legacyFiltersFromUrl(searchParams);
    if (JSON.stringify(legacy) !== JSON.stringify(legacyFilters)) setLegacyFilters(legacy);
    const uany = searchParams.get('meta_any') ?? '';
    if (uany !== dMetaAny) setMetaAny(uany);
    const utable = tableStateFromUrl(searchParams);
    if (!sameTableState(utable, tableState)) setTableState(utable);
    // Compare the serialised conditions so an identical set (from our own
    // write) doesn't remount every row — `parseConditionsFromParams` mints
    // fresh ids each call, which would drop focus otherwise.
    // The separators are control characters so they can't collide with a
    // user-typed key or value (`.` or `,` would: `key="a.b"` and
    // `key="a", op="b"` serialise identically). Keep them as `\0` / `\x01`
    // escapes, never literal bytes — a raw NUL in the source makes ripgrep
    // classify this file as binary and skip it entirely on a recursive
    // search, so nothing in Agents.tsx is greppable and it fails silently.
    const serialise = (cs: MetaCond[]) =>
      cs.map((c) => `${c.key}\0${c.op}\0${c.value}`).join('\x01');
    const urlConds = parseConditionsFromParams(searchParams);
    if (serialise(urlConds) !== serialise(dConditions)) setConditions(urlConds);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [searchParams]);

  const { columns: tableColumns } = useTableColumns('agents');
  // #1061: if the sorted column is hidden or removed, clear the sort back to default
  const sortId = tableState.sort?.id;
  const sortColumnVisible =
    !sortId ||
    sortId === 'pcId' ||
    tableColumns.some((c) => c.visible && c.id === sortId);
  useEffect(() => {
    if (!sortColumnVisible && tableColumns.length > 0) {
      setTableState((prev) => ({ ...prev, sort: null }));
    }
  }, [sortColumnVisible, tableColumns]);

  const statusFilter = parseStatusFilter(searchParams.get('status'));
  // #652: the Rollout "quarantined K" drill-down lands here with
  // `?quarantined=<version>`. Read it from the URL (not local state) so
  // the deep link is shareable and survives a refresh; cleared via the
  // chip below.
  const quarantined = searchParams.get('quarantined') ?? '';
  // #1721: the Settings command-key counts land here with
  // `?signing=<class>&signing_key=<kid:fingerprint>`; the server classifies
  // with the same SQL as the counts, so the list and the count agree.
  const signing = searchParams.get('signing') ?? '';
  const signingKey = searchParams.get('signing_key') ?? '';
  const signingParams = signing
    ? `&signing=${encodeURIComponent(signing)}` +
      (signingKey ? `&signing_key=${encodeURIComponent(signingKey)}` : '')
    : '';
  // The active filter set as query-string params, WITHOUT paging — shared by
  // the polled page query (which adds its own limit/offset below) and the
  // CSV export (which deliberately omits them so it walks every matching
  // row, not just the 50 on screen). Keeping one builder means the two can
  // never disagree about which filters are active.
  const tableKey = encodeTableState(tableState);
  // Legacy regexes share the visible column state, but retain their original
  // matching semantics until the operator replaces or clears that column.
  const requestFilters = { ...tableState.filters };
  for (const param of Object.keys(legacyFilters) as (keyof LegacyFilters)[]) {
    delete requestFilters[LEGACY_FILTERS[param]];
  }
  const requestState = { ...tableState, filters: requestFilters };
  const legacyParams = new URLSearchParams(legacyFilters).toString();
  const filterParams =
    (legacyParams ? `&${legacyParams}` : '') +
    (quarantined ? `&quarantined=${encodeURIComponent(quarantined)}` : '') +
    signingParams +
    (statusFilter !== 'all' ? `&status=${statusFilter}` : '') +
    // #1061: metadata conditions, global attribute search, sort.
    condParams +
    (dMetaAny ? `&meta_any=${encodeURIComponent(dMetaAny)}` : '');
  // The page request and the CSV export both carry the column sort/filters
  // as `table=`, so the export is exactly the rows the filters leave.
  const requestUrl = tableUrl(
    `/api/agents?limit=${PAGE_SIZE}&offset=${offset}${filterParams}`,
    requestState,
  );
  const { data, error, isLoading, isFetching, isPlaceholderData } = useQuery({
    queryKey: [
      'agents',
      legacyParams,
      quarantined,
      signingParams,
      offset,
      statusFilter,
      condParams,
      dMetaAny,
      tableKey,
    ],
    // Match the Dashboard cadence so the per-row online/offline badge
    // ages out a dropped agent within ~30s of the fleet-health tile.
    // #563: the status filter rides to the server, so the Dashboard's
    // `?status=offline` deep link pages over the whole fleet's
    // offline hosts instead of filtering the current page.
    // Legacy regex bookmarks and the quarantine prefilter are included
    // alongside the controlled column filters.
    queryFn: () =>
      apiFetchPaged<AgentRow[]>(requestUrl),
    refetchInterval: 30_000,
    // Keep the previous page rendered while a filter keystroke changes
    // the queryKey, so `isLoading` only flips true on the very first
    // load. Without this the whole screen fell back to the loading
    // state on every keystroke (the `if (isLoading) return` below),
    // remounting the filter inputs and dropping focus mid-type — the
    // Activity page never had this because it swaps only the table on
    // isLoading, not the whole screen.
    placeholderData: keepPreviousData,
  });
  const total = data?.total ?? 0;
  const baseControl = useInventoryTable(
    requestUrl,
    tableState,
    (next) => {
      setOffset(0);
      const filters = { ...next.filters };
      const remaining = { ...legacyFilters };
      for (const param of Object.keys(legacyFilters) as (keyof LegacyFilters)[]) {
        const id = LEGACY_FILTERS[param];
        if (JSON.stringify(filters[id]) !== JSON.stringify(tableState.filters[id])) {
          // Choosing checklist values replaces the legacy regex too; the
          // popover carries the old text along when only values change.
          if (filters[id]?.contains === legacyFilters[param]) {
            filters[id] = { ...filters[id], contains: undefined };
          }
          delete remaining[param];
        }
      }
      setLegacyFilters(remaining);
      setTableState({ ...next, filters });
    },
    total,
    // Overlay only while a changed sort/filter loads, not on the 30 s poll.
    isPlaceholderData,
  );
  const tableControl: ServerSortFilter = {
    ...baseControl,
    // The status checklist offers the same words the badge shows.
    loadCandidates: async (id) => {
      const page = await baseControl.loadCandidates(id);
      if (id !== 'status') return page;
      return {
        ...page,
        values: page.values.map((v) => ({ ...v, label: t(`status.${JSON.parse(v.value)}`) })),
      };
    },
    valueLabel: (value) => {
      const label = baseControl.valueLabel?.(value) ?? value;
      return label === 'online' || label === 'offline' ? t(`status.${label}`) : label;
    },
  };
  const [result, setResult] = useState<ActionResult | null>(null);
  // #495 (was: one shared mutation.isPending greyed out the action
  // buttons on every row): track pending pc_ids in a Set so only the
  // row actually in flight disables — the pattern Jobs/Activity use.
  const [pendingPcs, setPendingPcs] = useState<Set<string>>(new Set());
  const markPending = (pcId: string, on: boolean) =>
    setPendingPcs((prev) => {
      const next = new Set(prev);
      if (on) next.add(pcId);
      else next.delete(pcId);
      return next;
    });
  // A new search (or status-chip change) resets to page 1 — a stale
  // offset against a narrower result set would show an empty page.
  // Adjusted during render (not useEffect) so the reset lands BEFORE
  // the query fires, avoiding one wasted fetch at the old offset
  // (PR #559 review, gemini + claude).
  const [prevFilterKey, setPrevFilterKey] = useState({
    legacyParams,
    quarantined,
    signingParams,
    statusFilter,
    condParams,
    dMetaAny,
    tableKey,
  });
  if (
    prevFilterKey.legacyParams !== legacyParams ||
    prevFilterKey.quarantined !== quarantined ||
    prevFilterKey.signingParams !== signingParams ||
    prevFilterKey.statusFilter !== statusFilter ||
    prevFilterKey.condParams !== condParams ||
    prevFilterKey.dMetaAny !== dMetaAny ||
    prevFilterKey.tableKey !== tableKey
  ) {
    setPrevFilterKey({
      legacyParams,
      quarantined,
      signingParams,
      statusFilter,
      condParams,
      dMetaAny,
      tableKey,
    });
    setOffset(0);
  }

  const setStatusFilter = (next: StatusFilter) => {
    setSearchParams(
      (prev) => {
        const p = new URLSearchParams(prev);
        if (next === 'all') p.delete('status');
        else p.set('status', next);
        return p;
      },
      { replace: true },
    );
  };

  // #652: drop the quarantine drill-down filter, returning to the full
  // list. Other URL params (status) are preserved.
  const clearQuarantined = () => {
    setSearchParams(
      (prev) => {
        const p = new URLSearchParams(prev);
        p.delete('quarantined');
        return p;
      },
      { replace: true },
    );
  };

  // #1721: drop the command-key readiness drill-down.
  const clearSigning = () => {
    setSearchParams(
      (prev) => {
        const p = new URLSearchParams(prev);
        p.delete('signing');
        p.delete('signing_key');
        return p;
      },
      { replace: true },
    );
  };

  const ping = useMutation({
    mutationFn: (pcId: string) =>
      apiFetch<{ heartbeat: Heartbeat }>(`/api/agents/${encodeURIComponent(pcId)}/ping`, {
        method: 'POST',
      }),
  });
  const effective = useMutation({
    mutationFn: (pcId: string) =>
      apiFetch<EffectiveConfigResponse>(`/api/agents/${encodeURIComponent(pcId)}/effective_config`),
  });
  const groupsGet = useMutation({
    mutationFn: (pcId: string) =>
      apiFetch<AgentGroups>(`/api/agents/${encodeURIComponent(pcId)}/groups`),
  });
  const groupsPut = useMutation({
    mutationFn: ({ pcId, groups }: { pcId: string; groups: string[] }) =>
      apiFetch<AgentGroups>(`/api/agents/${encodeURIComponent(pcId)}/groups`, {
        method: 'PUT',
        body: JSON.stringify({ groups }),
      }),
  });
  const del = useMutation({
    mutationFn: (pcId: string) =>
      apiFetch(`/api/agents/${encodeURIComponent(pcId)}`, { method: 'DELETE' }),
  });

  // Land a finished action's value in the dialog — but ONLY if the dialog
  // is still showing that same action for that same PC. Closing the dialog
  // sets `result` to null, so an unguarded `setResult` on a request that
  // was already in flight would pop the dialog back open after the
  // operator dismissed it. Comparing pc_id + action also covers the case
  // where a slow first request settles after a second one opened the
  // dialog for something else — the stale response is dropped instead of
  // overwriting the newer result.
  const settleResult = (pcId: string, action: string, value: unknown) =>
    setResult((prev) =>
      prev && prev.pc_id === pcId && prev.action === action
        ? { pc_id: pcId, action, value }
        : prev,
    );

  const doPing = async (pcId: string) => {
    setResult({ pc_id: pcId, action: 'ping', value: '…' });
    markPending(pcId, true);
    try {
      const r = await ping.mutateAsync(pcId);
      settleResult(pcId, 'ping', r);
    } catch (e) {
      settleResult(pcId, 'ping', (e as Error).message);
    } finally {
      markPending(pcId, false);
    }
  };
  const doEffective = async (pcId: string) => {
    setResult({ pc_id: pcId, action: 'effective', value: '…' });
    markPending(pcId, true);
    try {
      const r = await effective.mutateAsync(pcId);
      settleResult(pcId, 'effective', r);
    } catch (e) {
      settleResult(pcId, 'effective', (e as Error).message);
    } finally {
      markPending(pcId, false);
    }
  };
  const doDelete = async (pcId: string) => {
    const ok = await confirm({
      title: t('delete.confirmTitle', { pcId }),
      description: t('delete.confirmDescription'),
      confirmLabel: t('delete.confirmButton'),
      danger: true,
    });
    if (!ok) return;
    markPending(pcId, true);
    try {
      await del.mutateAsync(pcId);
      toast.success(t('delete.success', { pcId }));
      // Drop it from the rendered list immediately rather than waiting
      // for the 30s poll. Partial key matches every paged/​filtered
      // ['agents', …] query.
      void queryClient.invalidateQueries({ queryKey: ['agents'] });
    } catch (e) {
      toast.error(formatError(e));
    } finally {
      markPending(pcId, false);
    }
  };
  const doGroups = async (pcId: string) => {
    // Unlike ping / effective this opens a native `window.prompt` first,
    // so the result dialog is deliberately NOT opened up front — an
    // overlay sitting behind the prompt reads as two stacked modals, and
    // a cancelled edit would leave a dialog saying "(cancelled)" for no
    // reason. The button's disabled state covers the (short) fetch.
    markPending(pcId, true);
    // Whether the dialog was opened during THIS invocation. The initial
    // groupsGet runs before the dialog exists, so a failure there has to
    // open it fresh — routing that through `settleResult` (which requires
    // a matching open result) would swallow the error entirely. Once the
    // dialog IS open, the dismissal guard applies as it does elsewhere.
    let opened = false;
    try {
      const current = await groupsGet.mutateAsync(pcId);
      const next = window.prompt(
        t('groupsPrompt', {
          pcId,
          current: current.groups.join(', ') || t('groupsNone'),
        }),
        current.groups.join(', '),
      );
      // Cancelled — nothing was changed, so say nothing.
      if (next === null) return;
      setResult({ pc_id: pcId, action: 'groups', value: t('groupsLoading') });
      opened = true;
      const list = next.split(',').map((s) => s.trim()).filter(Boolean);
      const updated = await groupsPut.mutateAsync({ pcId, groups: list });
      settleResult(pcId, 'groups', updated);
    } catch (e) {
      const msg = (e as Error).message;
      if (opened) settleResult(pcId, 'groups', msg);
      else setResult({ pc_id: pcId, action: 'groups', value: msg });
    } finally {
      markPending(pcId, false);
    }
  };

  // #csv-export: one CSV column per VISIBLE table column, in display order —
  // an operator's column picks / order double as their export shape, so
  // hiding a column hides it from the audit ledger too. `actions` has no
  // data and is dropped. Values are computed here rather than shared with
  // the row renderer below because a table cell is JSX (badges, links) and
  // a CSV field wants the plain text it stands for.
  const exportValue = (colId: string, a: AgentRow): string => {
    if (colId.startsWith('meta:')) {
      const key = colId.slice('meta:'.length);
      return a.meta?.find((m) => m.key === key)?.value ?? '';
    }
    switch (colId) {
      case 'status': {
        const online = isAgentOnline(a.last_heartbeat);
        const label = t(online ? 'status.online' : 'status.offline');
        const unresolved = unresolvedQuarantine(a.quarantined_versions, a.agent_version);
        return unresolved.length
          ? `${label} / ${t('quarantinedBadge')}: ${unresolved.join(', ')}`
          : label;
      }
      case 'pcId':
        return a.hostname && a.hostname.toLowerCase() !== a.pc_id.toLowerCase()
          ? `${a.pc_id} (${a.hostname})`
          : a.pc_id;
      case 'os':
        return a.os_family ?? '—';
      case 'agent':
        return a.agent_version ?? '—';
      case 'lastHeartbeat':
        return fmtIsoLocal(a.last_heartbeat);
      case 'lastLogon':
        return lastLogonCsv(a);
      case 'signing':
        return t(`signing.${signingState(a, backendKey)}`);
      case 'credential':
        return credentialUser(a) ?? t(`credential.${credentialState(a)}`);
      case 'cpu':
        return fmtPct(a.agent_cpu_pct);
      case 'rss':
        return fmtBytes(a.agent_rss_bytes);
      default:
        return '';
    }
  };

  const [exporting, setExporting] = useState(false);
  // #csv-import: `null` = dialog closed. The hidden file input below is
  // remounted via `importInputKey` after every selection rather than
  // clearing `.value`, so re-picking the SAME file still fires `onChange`
  // — an operator fixing a typo and re-importing the identical path is the
  // common case, not the exception.
  const [importState, setImportState] = useState<ImportState | null>(null);
  const [importInputKey, setImportInputKey] = useState(0);

  const onImportFileChange = async (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    setImportInputKey((k) => k + 1);
    if (!file) return;
    setImportState({ phase: 'loading', rows: [] });
    try {
      const text = await file.text();
      const parsed = parseCsv(text);
      if (parsed.length === 0) {
        toast.error(t('import.errors.empty'));
        setImportState(null);
        return;
      }
      const [header, ...dataRows] = parsed;
      if ((header[0] ?? '').trim().toLowerCase() !== 'pc_id') {
        toast.error(t('import.errors.header'));
        setImportState(null);
        return;
      }
      // Keep the header→column index mapping even when a header cell is
      // blank, so a stray empty column doesn't shift every later key's
      // values over by one.
      const headerCols: { name: string; col: number }[] = [];
      for (let col = 1; col < header.length; col++) {
        const name = (header[col] ?? '').trim();
        if (name) headerCols.push({ name, col });
      }
      if (headerCols.length === 0) {
        toast.error(t('import.errors.noColumns'));
        setImportState(null);
        return;
      }
      // Last row wins for a repeated pc_id — mirrors the backend's own
      // last-value-wins dedup for a repeated key within one PC's entries.
      const byPc = new Map<string, Record<string, string>>();
      for (const r of dataRows) {
        const pcId = (r[0] ?? '').trim();
        if (!pcId) continue;
        const values: Record<string, string> = {};
        for (const { name, col } of headerCols) values[name] = (r[col] ?? '').trim();
        byPc.set(pcId, values);
      }
      if (byPc.size === 0) {
        toast.error(t('import.errors.noRows'));
        setImportState(null);
        return;
      }
      // One unfiltered fetch of the whole fleet — same shape GET /api/agents
      // already returns for the table (`meta` decorates every row), so this
      // is the existence check AND the current-attribute snapshot in one
      // round trip instead of one GET per CSV row just to build the preview.
      const agents = await apiFetch<AgentRow[]>('/api/agents');
      const currentByPc = new Map<string, MetaEntry[]>(agents.map((a) => [a.pc_id, a.meta ?? []]));
      const rows: ImportRow[] = Array.from(byPc.entries()).map(([pcId, values]) => {
        const known = currentByPc.has(pcId);
        const changes = known ? diffMeta(currentByPc.get(pcId) ?? [], values) : [];
        return { pcId, known, values, changes };
      });
      setImportState({ phase: 'preview', rows });
    } catch (err) {
      toast.error(formatError(err));
      setImportState(null);
    }
  };

  const runImport = async () => {
    if (!importState || importState.phase !== 'preview') return;
    // Every KNOWN row runs, not just the ones the preview estimated a
    // change for: `changes` was computed from the fleet snapshot fetched
    // at file-select time, and something else (another operator, an
    // AD-sync job) may have edited that exact key in the meantime — a row
    // that looked like a no-op in the preview can be a real change by the
    // time "run" is clicked. Dropping such a row here would silently skip
    // it with nothing in the failure list to show for it. The per-row GET
    // right before merging (below) is what actually decides whether
    // anything changes; this filter only narrows to PCs the CSV can apply
    // to at all.
    const targets = importState.rows.filter((r) => r.known);
    if (targets.length === 0) return;
    setImportState({ ...importState, phase: 'running', progress: { done: 0, total: targets.length } });
    const failed: { pcId: string; error: string }[] = [];
    let success = 0;
    let doneCount = 0;
    await runWithConcurrency(
      targets,
      IMPORT_CONCURRENCY,
      async (row) => {
        try {
          // Re-fetch live, right before merging — the preview's `changes`
          // is only an estimate from whenever the file was selected, and
          // this is the "current attribute set" step of the merge-over-a
          // full-replace trick described on AgentMetaCard / put_meta:
          // skipping it would silently re-apply a stale snapshot over
          // anything changed since.
          const current = await apiFetch<AgentMeta>(`/api/agents/${encodeURIComponent(row.pcId)}/meta`);
          const merged = mergeMeta(current.entries, row.values);
          await apiFetch<AgentMeta>(`/api/agents/${encodeURIComponent(row.pcId)}/meta`, {
            method: 'PUT',
            body: JSON.stringify({ entries: merged }),
          });
          success++;
        } catch (err) {
          failed.push({ pcId: row.pcId, error: formatError(err) });
        }
      },
      () => {
        doneCount++;
        setImportState((prev) =>
          prev && prev.phase === 'running'
            ? { ...prev, progress: { done: doneCount, total: targets.length } }
            : prev,
        );
      },
    );
    void queryClient.invalidateQueries({ queryKey: ['agents'] });
    void queryClient.invalidateQueries({ queryKey: ['agent-meta-keys'] });
    setImportState((prev) =>
      prev ? { ...prev, phase: 'done', result: { success, failed } } : prev,
    );
  };

  const doExport = async () => {
    setExporting(true);
    try {
      // No `limit` — the endpoint then returns every filter-matching row,
      // independent of the client-side PAGE_SIZE pager. Same filters and
      // column sort/filter state the polled table query sends, so the export
      // always matches what's on screen.
      const rows = await apiFetch<AgentRow[]>(
        tableUrl(`/api/agents${filterParams ? `?${filterParams.replace(/^&/, '')}` : ''}`, requestState),
      );
      const cols = tableColumns.filter((c) => c.visible && c.id !== 'actions');
      const header = cols.map((c) => c.label);
      const csvRows = rows.map((a) => cols.map((c) => exportValue(c.id, a)));
      downloadCsv(exportFilename(new Date()), [header, ...csvRows]);
    } catch (e) {
      toast.error(formatError(e));
    } finally {
      setExporting(false);
    }
  };

  if (isLoading) {
    return (
      <div className="flex items-center gap-2 text-muted">
        <Loader2 className="size-4 animate-spin" />
        {t('loading')}
      </div>
    );
  }
  // Only take over the whole screen on the FIRST load failure. With
  // keepPreviousData a later error (e.g. typing an invalid regex → 400)
  // keeps the prior data, so we leave the filters mounted and show a
  // non-disruptive inline error below instead — otherwise an invalid
  // regex mid-type unmounts the inputs and the user can't backspace to
  // fix it (gemini #666).
  if (error && !data) {
    return (
      <>
        <ErrorCard title={t('errorTitle')} error={error} />
        {/* A stale bookmark's column sort/filter (e.g. a removed metadata
            key) is a 400 on the first load; let the operator drop it. */}
        {(tableState.sort || Object.keys(tableState.filters).length > 0) && (
          <Button variant="secondary" className="mt-2" onClick={() => { setLegacyFilters({}); setTableState(EMPTY_TABLE_STATE); }}>
            {t('common:table.filter.resetState')}
          </Button>
        )}
      </>
    );
  }
  // #563: rows arrive pre-filtered from the server; the fleet-wide
  // per-status counts ride the response headers so the chips stay
  // correct whichever chip is active (previously page-local).
  const visible = data?.rows ?? [];
  const onlineCount = data?.online ?? 0;
  const offlineCount = data?.offline ?? 0;
  // Headers missing (older backend) → fall back to the total so the
  // "All" chip never shows a bogus 0 against a populated table.
  const allCount =
    data?.online !== undefined && data?.offline !== undefined
      ? onlineCount + offlineCount
      : total;
  // One `now` snapshot for the whole render so the per-row badges
  // below agree on liveness for an agent sitting on the threshold.
  const now = Date.now();

  // Only the genuinely-empty fleet gets the onboarding card — a
  // filtered-empty page (search, status chip, or an out-of-range
  // offset) keeps the table chrome so the operator can clear the
  // filter / page back.
  if (
    total === 0 &&
    !quarantined &&
    !signing &&
    statusFilter === 'all' &&
    condParams === '' &&
    !dMetaAny &&
    Object.keys(tableState.filters).length === 0
  ) {
    return (
      <Card>
        <CardHeader className="items-center text-center">
          <Server className="size-10 text-muted" />
          <CardTitle>{t('empty.title')}</CardTitle>
        </CardHeader>
        <CardContent className="text-center text-muted">
          {t('empty.body')}
        </CardContent>
      </Card>
    );
  }



  return (
    <div className="space-y-4">
      <div className="flex items-baseline justify-between">
        <div className="flex items-center gap-2">
          <h2 className="text-xl">{t('title')}</h2>
          {/* In-flight cue for a filter query: with keepPreviousData the
              table keeps showing prior rows while the new query runs, so
              without this the refresh is invisible (claude #666). Mirrors
              the Activity page's isFetching spinner. */}
          {isFetching && !isLoading && (
            <Loader2 className="size-4 animate-spin text-muted" />
          )}
        </div>
        <div className="flex items-center gap-2">
          <Badge variant="violet">{t('countBadge', { count: total })}</Badge>
          {/* #csv-export: every filter-matching row, not just this page —
              PAGE_SIZE bounds the table, not the ledger. */}
          <Button variant="secondary" size="sm" onClick={doExport} disabled={exporting}>
            {exporting ? (
              <Loader2 className="size-3.5 animate-spin" />
            ) : (
              <Download className="size-3.5" />
            )}
            {t('export.button')}
          </Button>
          {/* #csv-import: bulk attribute update, operator-only like every
              other write action on this page (delete, groups, …). The file
              input itself stays invisible — a styled label button opening
              the OS picker matches the rest of the toolbar instead of the
              browser's default file-input chrome. `key` remounts the input
              after each pick so choosing the SAME file twice in a row still
              fires `onChange` (no `.value` to reset). */}
          {canOperate && (
            <>
              <input
                key={importInputKey}
                id="agents-import-file"
                type="file"
                accept=".csv,text/csv"
                className="sr-only"
                onChange={onImportFileChange}
              />
              {/* A disabled plain Button while a file is loading/running —
                  a <label> has no `disabled`, so re-opening the OS picker
                  mid-import has to be prevented by swapping it out instead. */}
              {importState?.phase === 'loading' || importState?.phase === 'running' ? (
                <Button variant="secondary" size="sm" disabled>
                  <Loader2 className="size-3.5 animate-spin" />
                  {t('import.button')}
                </Button>
              ) : (
                <Button variant="secondary" size="sm" asChild>
                  <label htmlFor="agents-import-file" className="cursor-pointer">
                    <Upload className="size-3.5" />
                    {t('import.button')}
                  </label>
                </Button>
              )}
            </>
          )}
        </div>
      </div>
      <p className="text-xs text-muted">
        <Trans
          ns="agents"
          i18nKey="intro"
          components={{
            inventoryLink: <Link to="/inventory" className="underline" />,
            strong: <strong />,
          }}
        />
      </p>

      {/* Liveness filter — the bridge to the Dashboard's "active /
          known" tile. Counts come from the same `isAgentOnline`
          threshold, so toggling "offline" answers "which hosts are
          the N that aren't connected?" directly. */}
      <div className="flex flex-wrap gap-3">
        {/* #1061: global attribute search — matches any metadata value.
            Only shown when metadata exists anywhere in the fleet. */}
        {metaKeys.length > 0 && (
          <div className="space-y-1">
            <Label htmlFor="agents-meta-any">{t('search.attributeAnyLabel')}</Label>
            <Input
              id="agents-meta-any"
              value={metaAny}
              onChange={(e) => setMetaAny(e.target.value)}
              placeholder={t('search.attributeAnyPlaceholder')}
              className="h-8 w-52"
            />
          </div>
        )}

      </div>

      {/* #1061: metadata condition rows — [key][op][value], AND'd. Only
          when metadata exists; value input hides for presence-only ops. */}
      {metaKeys.length > 0 && (
        <div className="space-y-1.5">
          {conditions.map((c) => (
            <div key={c.id} className="flex flex-wrap items-center gap-1.5">
              <Select
                value={c.key}
                onChange={(e) => updateCond(c.id, { key: e.target.value })}
                className="h-8 w-40"
                aria-label={t('search.conditionKey')}
              >
                {metaKeys.map((k) => (
                  <option key={k} value={k}>
                    {k}
                  </option>
                ))}
              </Select>
              <Select
                value={c.op}
                onChange={(e) => updateCond(c.id, { op: e.target.value as MetaOp })}
                className="h-8 w-36"
                aria-label={t('search.conditionOp')}
              >
                {META_OPS.map((op) => (
                  <option key={op} value={op}>
                    {t(`search.ops.${op}`)}
                  </option>
                ))}
              </Select>
              {OPS_WITH_VALUE.includes(c.op) && (
                <Input
                  value={c.value}
                  onChange={(e) => updateCond(c.id, { value: e.target.value })}
                  placeholder={t('search.conditionValue')}
                  aria-label={t('search.conditionValue')}
                  className="h-8 w-44"
                />
              )}
              <Button
                variant="ghost"
                size="sm"
                aria-label={t('search.conditionRemove')}
                onClick={() => removeCond(c.id)}
              >
                <X className="size-4" />
              </Button>
            </div>
          ))}
          <Button variant="ghost" size="sm" onClick={addCond}>
            <Plus className="size-4" />
            <span className="ml-2">{t('search.addCondition')}</span>
          </Button>
        </div>
      )}

      {/* Liveness chips + active quarantine drill-down. */}
      <div className="flex flex-wrap items-center gap-2">
        {(['all', 'online', 'offline'] as const).map((s) => {
          // #563: every chip shows its fleet-wide (q-matching) count
          // from the response headers — no longer page-local.
          const count =
            s === 'online' ? onlineCount
            : s === 'offline' ? offlineCount
            : allCount;
          const selected = statusFilter === s;
          return (
            <button
              key={s}
              type="button"
              onClick={() => setStatusFilter(s)}
              aria-pressed={selected}
              className={cn(
                'rounded-full border px-3 py-1 text-xs font-medium transition-colors',
                selected
                  ? s === 'offline'
                    ? 'border-transparent bg-danger/15 text-danger'
                    : s === 'online'
                      ? 'border-transparent bg-success/15 text-success'
                      : 'border-transparent bg-violet/15 text-violet'
                  : 'border-border text-muted hover:bg-muted/10',
              )}
            >
              {t(`filter.${s}`, { count })}
            </button>
          );
        })}
        {/* #652: active quarantine drill-down, arrived via the Rollout
            link. Clearable to return to the full list. */}
        {quarantined && (
          <button
            type="button"
            onClick={clearQuarantined}
            className="inline-flex items-center gap-1 rounded-full border border-danger/40 bg-danger/10 px-3 py-1 text-xs font-medium text-danger transition-colors hover:bg-danger/20"
            title={t('quarantinedChipTitle')}
          >
            <AlertTriangle className="size-3" />
            {t('quarantinedChip', { version: quarantined })}
            <span aria-hidden>✕</span>
          </button>
        )}
        {signing && (
          <button
            type="button"
            onClick={clearSigning}
            className="inline-flex items-center gap-1 rounded-full border border-transparent bg-violet/15 px-3 py-1 text-xs font-medium text-violet transition-colors hover:bg-violet/25"
            title={t('signingChipTitle')}
          >
            {t('signingChip', {
              state: t(`signingState.${signing}`, { defaultValue: signing }),
              key: signingKey.split(':')[0] ?? '',
            })}
            <span aria-hidden>✕</span>
          </button>
        )}
      </div>
      {/* Non-disruptive error (e.g. an invalid-regex 400) — the filters
          above stay mounted so the user can fix the pattern in place. */}
      {error && (
        <p className="text-xs text-danger">
          {t('errorTitle')}: {(error as Error).message}
        </p>
      )}
      <Table resizeKey="agents" picker metaColumns sortFilter="server" serverSortFilter={tableControl}>
        <TableHeader>
          <TableRow>
            <TableHead colId="status">{t('columns.status')}</TableHead>
            {/* pc_id is usually COMPUTERNAME lower-cased, so a separate
                hostname column duplicated it. The hostname now rides the
                pc_id cell, shown only when it genuinely differs. pc_id is
                the row identity + detail link, so it's never hideable. */}
            <TableHead colId="pcId">{t('columns.pcId')}</TableHead>
            <TableHead colId="os">{t('columns.os')}</TableHead>
            <TableHead colId="agent">{t('columns.agent')}</TableHead>
            <TableHead colId="lastHeartbeat">{t('columns.lastHeartbeat')}</TableHead>
            <TableHead colId="lastLogon" title={t('columnTitles.lastLogon')}>{t('columns.lastLogon')}</TableHead>
            <TableHead colId="signing" sortable={false} filterable={false} title={t('columnTitles.signing')}>{t('columns.signing')}</TableHead>
            <TableHead colId="credential" title={t('columnTitles.credential')}>{t('columns.credential')}</TableHead>
            <TableHead colId="cpu" className="text-right" title={t('columnTitles.cpu')}>
              {t('columns.cpu')}
            </TableHead>
            <TableHead colId="rss" className="text-right" title={t('columnTitles.rss')}>
              {t('columns.rss')}
            </TableHead>
            <TableHead colId="actions" sortable={false} filterable={false}>{t('columns.actions')}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {visible.map((a) => {
            const online = isAgentOnline(a.last_heartbeat, now);
            // #652 follow-up: only quarantine entries NEWER than the
            // running version are unresolved. An older rolled-back
            // version is healed once the agent adopted a newer build, so
            // it must not keep raising a badge — otherwise a 3000-host
            // fleet carries stale badges with no fleet-scale way to clear
            // them.
            const unresolvedVersions = unresolvedQuarantine(a.quarantined_versions, a.agent_version);
            return (
              <TableRow key={a.pc_id} pcId={a.pc_id}>
                <TableCell label={t('columns.status')}>
                  <div className="flex flex-col items-start gap-1">
                    <Badge
                      variant={online ? 'success' : 'danger'}
                      title={t(online ? 'status.onlineTitle' : 'status.offlineTitle')}
                    >
                      <span
                        className={cn(
                          'mr-1.5 inline-block size-1.5 rounded-full',
                          online ? 'bg-success' : 'bg-danger',
                        )}
                      />
                      {t(online ? 'status.online' : 'status.offline')}
                    </Badge>
                    {/* #652: per-row quarantine badge so the drill-down
                        list is actionable — the version(s) this host
                        rolled back show on hover. */}
                    {unresolvedVersions.length > 0 && (
                      <Badge
                        variant="danger"
                        title={t('quarantinedBadgeTitle', {
                          versions: unresolvedVersions.join(', '),
                        })}
                      >
                        <AlertTriangle className="mr-1 size-3" />
                        {t('quarantinedBadge')}
                      </Badge>
                    )}
                  </div>
                </TableCell>
                <TableCell label={t('columns.pcId')}>
                  <Link
                    to={`/agents/${encodeURIComponent(a.pc_id)}`}
                    className="hover:underline"
                    title={t('rowLinkTitle')}
                  >
                    <code className="text-xs">{a.pc_id}</code>
                  </Link>
                  {/* Show hostname only when it differs from pc_id beyond
                      casing — otherwise it's the same value (e.g. MINIPC
                      vs minipc) and just noise. */}
                  {a.hostname &&
                    a.hostname.toLowerCase() !== a.pc_id.toLowerCase() && (
                      <div className="text-muted text-[10px]">{a.hostname}</div>
                    )}
                </TableCell>
                <TableCell label={t('columns.os')} className="text-muted text-xs">{a.os_family ?? '—'}</TableCell>
                <TableCell label={t('columns.agent')} className="text-muted text-xs">{a.agent_version ?? '—'}</TableCell>
                <TableCell label={t('columns.lastHeartbeat')} className="text-muted text-xs">{fmtIsoLocal(a.last_heartbeat)}</TableCell>
                <TableCell label={t('columns.lastLogon')} className="text-xs">
                  {a.last_logon_display_name || a.last_logon_user ? (
                    <div className="flex flex-col">
                      {/* Display name as the primary line; fall back to the
                          login name when there's no display name (common for
                          local / domain accounts where LastLoggedOnDisplayName
                          is an EMPTY STRING, not null — so `||`, not `??`,
                          which would render the empty string). Show the login
                          name as a secondary line only when a display name is
                          actually present. */}
                      <span>{a.last_logon_display_name || a.last_logon_user}</span>
                      {a.last_logon_display_name && a.last_logon_user && (
                        <code className="text-muted text-[10px]">{a.last_logon_user}</code>
                      )}
                    </div>
                  ) : (
                    <span className="text-muted">—</span>
                  )}
                </TableCell>
                <TableCell label={t('columns.signing')}>
                  <SigningBadge agent={a} backend={backendKey} />
                </TableCell>
                <TableCell label={t('columns.credential')}>
                  <CredentialBadge agent={a} />
                </TableCell>
                <TableCell label={t('columns.cpu')} sortValue={a.agent_cpu_pct ?? undefined} className="text-right text-muted text-xs">{fmtPct(a.agent_cpu_pct)}</TableCell>
                <TableCell label={t('columns.rss')} sortValue={a.agent_rss_bytes ?? undefined} className="text-right text-muted text-xs">{fmtBytes(a.agent_rss_bytes)}</TableCell>
                <TableCell>
                  {/* #actions-menu: was a row of standalone icon buttons
                      (facts / ping / groups / effective / delete), which
                      wrapped to two lines per row and left no room to add
                      the job-run / activity / events entry points the
                      operator actually wants from the fleet roster.
                      Collapsed into one dropdown so the column stays a
                      fixed narrow width regardless of how many actions
                      it carries. */}
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button
                        variant="secondary"
                        size="sm"
                        aria-label={t('actions.menuAria', { pcId: a.pc_id })}
                      >
                        {t('actions.menu')}
                        <ChevronDown className="size-3" />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      <DropdownMenuItem asChild>
                        <Link to={`/inventory?pc=${encodeURIComponent(a.pc_id)}`}>
                          <ScrollText className="size-4 shrink-0" />
                          {t('actions.facts')}
                        </Link>
                      </DropdownMenuItem>
                      {canSee('run') && (
                        <DropdownMenuItem asChild>
                          <Link to={`/run?pc=${encodeURIComponent(a.pc_id)}`}>
                            <Terminal className="size-4 shrink-0" />
                            {t('actions.openRun')}
                          </Link>
                        </DropdownMenuItem>
                      )}
                      {canSee('exec') && (
                        <DropdownMenuItem asChild>
                          <Link to={`/exec?pc=${encodeURIComponent(a.pc_id)}`}>
                            <Play className="size-4 shrink-0" />
                            {t('actions.runJob')}
                          </Link>
                        </DropdownMenuItem>
                      )}
                      {canSee('activity') && (
                        <DropdownMenuItem asChild>
                          <Link to={`/activity?pc_id=${encodeURIComponent(a.pc_id)}`}>
                            <History className="size-4 shrink-0" />
                            {t('actions.viewActivity')}
                          </Link>
                        </DropdownMenuItem>
                      )}
                      {canSee('events') && (
                        <DropdownMenuItem asChild>
                          <Link to={`/events?pc=${encodeURIComponent(a.pc_id)}`}>
                            <CalendarClock className="size-4 shrink-0" />
                            {t('actions.viewEvents')}
                          </Link>
                        </DropdownMenuItem>
                      )}
                      {canOperate && canSee('remote') && (
                        <DropdownMenuItem asChild>
                          <Link to={`/remote/${encodeURIComponent(a.pc_id)}`}>
                            <MonitorPlay className="size-4 shrink-0" />
                            {t('actions.remoteScreen')}
                          </Link>
                        </DropdownMenuItem>
                      )}
                      <DropdownMenuSeparator />
                      <DropdownMenuItem
                        onSelect={() => doPing(a.pc_id)}
                        disabled={pendingPcs.has(a.pc_id)}
                      >
                        <Activity className="size-4 shrink-0" />
                        {t('actions.ping')}
                      </DropdownMenuItem>
                      <DropdownMenuItem
                        onSelect={() => doGroups(a.pc_id)}
                        disabled={pendingPcs.has(a.pc_id)}
                      >
                        <Users className="size-4 shrink-0" />
                        {t('actions.groups')}
                      </DropdownMenuItem>
                      <DropdownMenuItem
                        onSelect={() => doEffective(a.pc_id)}
                        disabled={pendingPcs.has(a.pc_id)}
                      >
                        <Settings2 className="size-4 shrink-0" />
                        {t('actions.effective')}
                      </DropdownMenuItem>
                      <DropdownMenuSeparator />
                      <DropdownMenuItem
                        variant="danger"
                        onSelect={() => doDelete(a.pc_id)}
                        disabled={!canOperate || pendingPcs.has(a.pc_id)}
                        title={canOperate ? undefined : t('rbac.operatorRequired', { ns: 'common' })}
                      >
                        <Trash2 className="size-4 shrink-0" />
                        {t('actions.delete')}
                      </DropdownMenuItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </TableCell>
              </TableRow>
            );
          })}
          {visible.length === 0 && (
            <TableRow>
              <TableCell spanAll className="text-center text-muted text-sm py-6">
                {t('filterEmpty')}
              </TableCell>
            </TableRow>
          )}
        </TableBody>
      </Table>

      {(offset > 0 || total > PAGE_SIZE) && (
        <div className="flex items-center gap-2">
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setOffset(Math.max(0, offset - PAGE_SIZE))}
            disabled={offset === 0}
          >
            {t('prev')}
          </Button>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setOffset(offset + PAGE_SIZE)}
            disabled={offset + PAGE_SIZE >= total}
          >
            {t('next')}
          </Button>
          <span className="text-xs text-muted">
            {t('pageRange', {
              from: Math.min(offset + 1, total),
              to: Math.min(offset + PAGE_SIZE, total),
              total,
            })}
          </span>
        </div>
      )}

      {/* Action result (ping / groups / effective). This used to render as
          a card appended after the table + pager, i.e. below up to
          PAGE_SIZE rows — clicking `ping` on the first row produced its
          feedback entirely off-screen, so the operator had to scroll to
          the bottom to learn anything happened. A modal puts the result
          (and the in-flight `…` placeholder, which is the only immediate
          cue the click registered) in the viewport regardless of scroll
          position, and still gives the JSON payload room to be read —
          which a 4s toast would not. `delete` keeps its toast: it has no
          payload, just a one-line outcome. */}
      <Dialog
        open={result !== null}
        onOpenChange={(open) => {
          if (!open) setResult(null);
        }}
      >
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            {/* Guarded: `result` goes null the instant the dialog starts
                closing, so an unguarded title would flash an empty <code>
                and a bare amber Badge through the fade-out. */}
            <DialogTitle className="flex items-center gap-2 text-base">
              {result && (
                <>
                  <code className="text-xs">{result.pc_id}</code>
                  <Badge variant="amber">{result.action}</Badge>
                </>
              )}
            </DialogTitle>
            <DialogDescription>{t('resultDialog.description')}</DialogDescription>
          </DialogHeader>
          {/* `result` is null while the dialog animates closed — guard so
              the last frame doesn't crash on `result.value`. */}
          {result && <JsonOutput value={result.value} />}
          <DialogFooter>
            <DialogClose asChild>
              <Button variant="secondary" size="sm">
                {t('resultDialog.close')}
              </Button>
            </DialogClose>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* #csv-import: preview → run, in one dialog. Closing is blocked while
          `running` (see onOpenChange) — a mid-flight close wouldn't stop the
          in-flight requests anyway, and losing the progress/result view
          would make it look like nothing happened. */}
      <Dialog
        open={importState !== null}
        onOpenChange={(open) => {
          if (!open && importState?.phase !== 'running') setImportState(null);
        }}
      >
        <DialogContent className="max-w-4xl">
          <DialogHeader>
            <DialogTitle>{t('import.dialogTitle')}</DialogTitle>
            <DialogDescription>{t('import.dialogDescription')}</DialogDescription>
          </DialogHeader>

          {importState?.phase === 'loading' && (
            <div className="flex items-center gap-2 text-muted text-sm">
              <Loader2 className="size-4 animate-spin" />
              {t('import.loadingFleet')}
            </div>
          )}

          {importState && importState.phase !== 'loading' && (
            <div className="space-y-3">
              {(() => {
                const unknownRows = importState.rows.filter((r) => !r.known);
                const changeCount = importState.rows.reduce((n, r) => n + r.changes.length, 0);
                return (
                  <>
                    <p className="text-sm">
                      {t('import.summary', { pcCount: importState.rows.length, changeCount })}
                    </p>
                    {unknownRows.length > 0 && (
                      <div className="rounded-md border border-danger/40 bg-danger/10 p-3 text-xs text-danger">
                        <p className="font-medium">
                          {t('import.unknownWarningTitle', { count: unknownRows.length })}
                        </p>
                        <ul className="mt-1 max-h-24 list-disc space-y-0.5 overflow-y-auto pl-4">
                          {unknownRows.map((r) => (
                            <li key={r.pcId}>
                              <code>{r.pcId}</code>
                            </li>
                          ))}
                        </ul>
                      </div>
                    )}
                  </>
                );
              })()}

              <div className="max-h-[40vh] overflow-y-auto rounded-md border border-border">
                <table className="w-full text-xs">
                  <thead className="sticky top-0 bg-card">
                    <tr>
                      <th className="p-2 text-left">{t('import.colPcId')}</th>
                      <th className="p-2 text-left">{t('import.colKey')}</th>
                      <th className="p-2 text-left">{t('import.colChange')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {importState.rows.flatMap((r) => {
                      if (!r.known) {
                        return [
                          <tr key={r.pcId} className="border-t border-border text-muted">
                            <td className="p-2 align-top">
                              <code>{r.pcId}</code>
                            </td>
                            <td className="p-2" colSpan={2}>
                              {t('import.skippedUnknown')}
                            </td>
                          </tr>,
                        ];
                      }
                      if (r.changes.length === 0) {
                        return [
                          <tr key={r.pcId} className="border-t border-border text-muted">
                            <td className="p-2 align-top">
                              <code>{r.pcId}</code>
                            </td>
                            <td className="p-2" colSpan={2}>
                              {t('import.noChange')}
                            </td>
                          </tr>,
                        ];
                      }
                      return r.changes.map((c, i) => (
                        <tr key={`${r.pcId}-${c.key}`} className="border-t border-border">
                          {i === 0 && (
                            <td className="p-2 align-top" rowSpan={r.changes.length}>
                              <code>{r.pcId}</code>
                            </td>
                          )}
                          <td className="p-2 align-top">{c.key}</td>
                          <td className="p-2 align-top">
                            <Badge
                              variant={
                                c.kind === 'add' ? 'success' : c.kind === 'remove' ? 'danger' : 'amber'
                              }
                            >
                              {t(`import.kind.${c.kind}`)}
                            </Badge>{' '}
                            {c.kind === 'add' && <span>{c.newValue}</span>}
                            {c.kind === 'remove' && (
                              <span className="text-muted line-through">{c.oldValue}</span>
                            )}
                            {c.kind === 'update' && (
                              <span>
                                <span className="text-muted line-through">{c.oldValue}</span>
                                {' → '}
                                {c.newValue}
                              </span>
                            )}
                          </td>
                        </tr>
                      ));
                    })}
                  </tbody>
                </table>
              </div>

              {importState.phase === 'running' && importState.progress && (
                <div className="space-y-1">
                  <div className="h-2 w-full rounded-full bg-muted/20">
                    <div
                      className="h-2 rounded-full bg-accent transition-all"
                      style={{
                        width: `${Math.round(
                          (importState.progress.done / importState.progress.total) * 100,
                        )}%`,
                      }}
                    />
                  </div>
                  <p className="text-xs text-muted">
                    {t('import.progress', {
                      done: importState.progress.done,
                      total: importState.progress.total,
                    })}
                  </p>
                </div>
              )}

              {importState.phase === 'done' && importState.result && (
                <div className="space-y-2">
                  <p className="text-sm">
                    {t('import.resultSummary', {
                      success: importState.result.success,
                      failed: importState.result.failed.length,
                    })}
                  </p>
                  {importState.result.failed.length > 0 && (
                    <ul className="max-h-40 space-y-0.5 overflow-y-auto rounded-md border border-danger/40 bg-danger/10 p-2 text-xs text-danger">
                      {importState.result.failed.map((f) => (
                        <li key={f.pcId}>
                          <code>{f.pcId}</code>: {f.error}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
            </div>
          )}

          <DialogFooter>
            {importState?.phase === 'preview' && (
              <>
                <Button variant="ghost" size="sm" onClick={() => setImportState(null)}>
                  {t('import.cancel')}
                </Button>
                <Button
                  size="sm"
                  onClick={runImport}
                  // Not gated on `changes.length` — that's only the
                  // file-select-time estimate, and disabling here on top of
                  // filtering the run by it (see runImport) would make a
                  // row that drifted after the preview both unrunnable
                  // and, once every row looks like a no-op, the whole
                  // button unusable, with no way to force a re-check.
                  disabled={importState.rows.every((r) => !r.known)}
                >
                  {t('import.execute')}
                </Button>
              </>
            )}
            {importState?.phase === 'running' && (
              <Button size="sm" disabled>
                <Loader2 className="size-4 animate-spin" />
                {t('import.running')}
              </Button>
            )}
            {importState?.phase === 'done' && (
              <Button size="sm" onClick={() => setImportState(null)}>
                {t('import.close')}
              </Button>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
