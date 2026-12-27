import type { ComponentProps } from 'react';

import { loadForegroundTitles } from '@/pages/foregroundTitleDetails';
import { OperationalTimeline } from './OperationalTimeline';

type Props = ComponentProps<typeof OperationalTimeline>;

export function ForegroundLaneWithTitles({ foreground, ...props }: Omit<Props, 'events'>) {
  return (
    <OperationalTimeline
      {...props}
      events={[]}
      foreground={foreground && { ...foreground, loadTitles: loadForegroundTitles }}
    />
  );
}
