import { type ReactNode, useEffect, useId, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';

import { Select } from '@/components/ui/select';
import { ApiError, apiFetch } from '@/lib/api';
import { fmtIsoLocal } from '@/lib/utils';

export type AppSpan = {
  id: string;
  pc_id: string;
  app: string;
  start_ms: number;
  end_ms: number;
};

type TitleSpan = { title: string; start_ms: number; end_ms: number; expires_ms: number };
type Selection = { id: string; mode: 'hover' | 'focus' | 'pinned' };

const localTime = (ms: number) => fmtIsoLocal(new Date(ms).toISOString());

function WindowTitles({ pc, id }: { pc: string; id: string }) {
  const { t } = useTranslation('events');
  // Deliberately not a query: window titles belong only to this open detail.
  const [titles, setTitles] = useState<TitleSpan[] | 'error' | null>(null);
  useEffect(() => {
    const ctl = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;

    function showUnexpired(rows: TitleSpan[]) {
      const now = Date.now();
      const kept = rows.filter((row) => row.expires_ms > now);
      setTitles(kept);
      const next = kept.reduce((min, row) => Math.min(min, row.expires_ms), Infinity);
      if (Number.isFinite(next)) {
        timer = setTimeout(() => showUnexpired(kept), next - now);
      }
    }

    apiFetch<{ titles: TitleSpan[] }>(
      `/api/app_usage/titles/${encodeURIComponent(pc)}/${encodeURIComponent(id)}`,
      { signal: ctl.signal, cache: 'no-store' },
    ).then(
      ({ titles: rows }) => {
        if (!ctl.signal.aborted) showUnexpired(rows);
      },
      (error: unknown) => {
        if (!ctl.signal.aborted) {
          setTitles(error instanceof ApiError && error.status === 404 ? [] : 'error');
        }
      },
    );
    return () => {
      ctl.abort();
      clearTimeout(timer);
    };
  }, [pc, id]);

  if (!titles) return <p>{t('foreground.loadingTitles')}</p>;
  if (titles === 'error') return <p>{t('foreground.titleError')}</p>;
  if (!titles.length) return <p>{t('foreground.noTitles')}</p>;

  return (
    <ul className="space-y-1">
      {titles.map((row) => (
        <li key={row.start_ms} className="break-words">
          <span className="text-fg">{row.title}</span>{' '}
          <span>{t('foreground.interval', { from: localTime(row.start_ms), to: localTime(row.end_ms) })}</span>
        </li>
      ))}
    </ul>
  );
}

export function ForegroundLane({
  spans,
  from,
  to,
  labelWidth,
  gap,
  canReadTitles,
  overlays,
  axis,
}: {
  spans: readonly AppSpan[];
  from: number;
  to: number;
  labelWidth: number;
  gap: number;
  canReadTitles: boolean;
  overlays: ReactNode;
  axis: ReactNode;
}) {
  const { t } = useTranslation('events');
  const detailId = useId();
  const picker = useRef<HTMLSelectElement>(null);
  const [selection, setSelection] = useState<Selection | null>(null);
  const [tabStop, setTabStop] = useState<string | null>(null);
  const intervals = useMemo(() => {
    const pct = (ms: number) => ((ms - from) / (to - from)) * 100;
    return spans
      .filter((s) => s.start_ms < to && s.end_ms > from)
      .sort((a, b) => a.start_ms - b.start_ms)
      .map((s) => {
        const left = pct(Math.max(s.start_ms, from));
        const times = { from: localTime(s.start_ms), to: localTime(s.end_ms) };
        return {
          id: s.id,
          pc: s.pc_id,
          app: s.app,
          times,
          label: t('foreground.span', { app: s.app, ...times }),
          left,
          width: pct(Math.min(s.end_ms, to)) - left,
        };
      });
  }, [spans, from, to, t]);
  const current = selection && intervals.find((s) => s.id === selection.id);
  const active = tabStop && intervals.some((s) => s.id === tabStop) ? tabStop : intervals[0]?.id;

  useEffect(() => {
    if (!current) return;
    const dismiss = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !e.defaultPrevented) setSelection(null);
    };
    const hideWhenLeaving = () => {
      if (document.hidden) setSelection(null);
    };
    document.addEventListener('keydown', dismiss);
    document.addEventListener('visibilitychange', hideWhenLeaving);
    return () => {
      document.removeEventListener('keydown', dismiss);
      document.removeEventListener('visibilitychange', hideWhenLeaving);
    };
  }, [current]);

  if (!intervals.length) return axis;
  const paint = '#d946ef';

  return (
    <>
      <div className="flex items-center" style={{ gap }}>
        <div className="flex shrink-0 items-center gap-1.5 text-xs text-muted" style={{ width: labelWidth }}>
          <span className="size-2 shrink-0 rounded-sm" style={{ backgroundColor: paint }} />
          <span>{t('foreground.lane')}</span>
        </div>
        <div className="relative h-6 min-w-0 flex-1 overflow-hidden rounded-sm bg-muted/10">
          {intervals.map((s, i) => (
            <button
              key={s.id}
              type="button"
              aria-label={s.label}
              aria-expanded={current?.id === s.id}
              aria-controls={current?.id === s.id ? detailId : undefined}
              tabIndex={s.id === active ? 0 : -1}
              className="absolute inset-y-0 min-w-px cursor-pointer truncate rounded-sm text-[10px] text-black hover:z-10 focus-visible:z-10 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-fg"
              style={{ left: `${s.left}%`, width: `${s.width}%`, backgroundColor: paint }}
              onPointerEnter={(e) => {
                if (e.pointerType === 'mouse') {
                  setSelection((prev) =>
                    !prev || prev.mode === 'hover' ? { id: s.id, mode: 'hover' } : prev,
                  );
                }
              }}
              onPointerLeave={() => {
                setSelection((prev) => (prev?.id === s.id && prev.mode === 'hover' ? null : prev));
              }}
              onFocus={() => {
                setTabStop(s.id);
                setSelection((prev) =>
                  prev?.id === s.id && prev.mode === 'pinned' ? prev : { id: s.id, mode: 'focus' },
                );
              }}
              onBlur={() => {
                setSelection((prev) => (prev?.id === s.id && prev.mode === 'focus' ? null : prev));
              }}
              onClick={() => {
                setSelection((prev) =>
                  prev?.id === s.id && prev.mode === 'pinned' ? null : { id: s.id, mode: 'pinned' },
                );
              }}
              onKeyDown={(e) => {
                let next: number;
                if (e.key === 'ArrowLeft') next = Math.max(0, i - 1);
                else if (e.key === 'ArrowRight') next = Math.min(intervals.length - 1, i + 1);
                else if (e.key === 'Home') next = 0;
                else if (e.key === 'End') next = intervals.length - 1;
                else return;
                e.preventDefault();
                e.currentTarget.parentElement?.querySelectorAll('button')[next]?.focus();
              }}
            >
              {s.app}
            </button>
          ))}
          {overlays}
        </div>
      </div>
      {axis}
      <div className="space-y-1">
        {/* Short periods can be literally a pixel wide on the timeline. The
            picker exposes every span with a full-size touch target. */}
        <Select
          ref={picker}
          aria-label={t('foreground.pick')}
          value={selection?.mode === 'pinned' && current ? current.id : ''}
          onChange={(e) => setSelection(e.target.value ? { id: e.target.value, mode: 'pinned' } : null)}
          className="h-10 w-full max-w-md text-xs"
        >
          <option value="">{t('foreground.pick')}</option>
          {intervals.map((s) => (
            <option key={s.id} value={s.id}>{s.label}</option>
          ))}
        </Select>
        {current && (
          <div id={detailId} className="rounded-sm border border-border bg-card px-2 py-1.5 text-xs text-muted">
            <div role="status" className="space-y-1">
              <p className="break-words">
                <strong className="text-fg">{current.app}</strong>{' '}
                {t('foreground.interval', current.times)}
              </p>
              {canReadTitles && <WindowTitles key={current.id} pc={current.pc} id={current.id} />}
            </div>
            {selection?.mode === 'pinned' && (
              <button
                type="button"
                className="mt-1 min-h-8 underline"
                onClick={() => {
                  setSelection(null);
                  picker.current?.focus();
                }}
              >
                {t('foreground.close')}
              </button>
            )}
          </div>
        )}
      </div>
    </>
  );
}
