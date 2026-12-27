import type { TitleSpan } from '@/components/ForegroundLane';
import { ApiError, apiFetch } from '@/lib/api';

export async function loadForegroundTitles(pc: string, id: string, signal: AbortSignal): Promise<TitleSpan[]> {
  try {
    const { titles } = await apiFetch<{ titles: TitleSpan[] }>(
      `/api/app_usage/titles/${encodeURIComponent(pc)}/${encodeURIComponent(id)}`,
      { signal, cache: 'no-store' },
    );
    return titles;
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return [];
    throw error;
  }
}
