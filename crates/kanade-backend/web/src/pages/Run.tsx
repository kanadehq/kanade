import { useMutation } from '@tanstack/react-query';
import { Loader2, Play } from 'lucide-react';
import { useState } from 'react';
import { Trans, useTranslation } from 'react-i18next';
import { Link, useSearchParams } from 'react-router-dom';

import { ErrorCard } from '@/components/ErrorCard';
import { ExitCodeBadge } from '@/components/ExitCodeBadge';
import { PcPicker } from '@/components/PcPicker';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { useConfirm } from '@/components/ui/confirm-dialog';
import { Input } from '@/components/ui/input';
import { JsonOutput } from '@/components/ui/json-output';
import { Label } from '@/components/ui/label';
import { Select } from '@/components/ui/select';
import { Textarea } from '@/components/ui/textarea';
import { activityUrl } from '@/lib/activityUrl';
import { apiFetch } from '@/lib/api';
import { useAuth } from '@/lib/auth';
import type { ExecResult } from '@/lib/types';

type RunAsValue = 'system' | 'user' | 'system_gui';

type RunBody = {
  pc_id: string;
  shell: string;
  script: string;
  timeout_secs: number;
  run_as: RunAsValue;
  // The API accepts this legacy field as an alias for exec_id.
  job_id?: string;
};

export function Run() {
  const { t } = useTranslation('run');
  const { hasRole } = useAuth();
  const confirm = useConfirm();
  const canOperate = hasRole('operator');
  const [searchParams] = useSearchParams();
  // Seed once, as on Exec: later picker edits must not be overwritten by the URL.
  const [pcId, setPcId] = useState(() => searchParams.get('pc') ?? '');
  const [shell, setShell] = useState('powershell');
  const [runAs, setRunAs] = useState<RunAsValue>('system');
  const [timeout, setTimeout] = useState(60);
  const [jobId, setJobId] = useState('');
  const [script, setScript] = useState('');

  const mut = useMutation({
    mutationFn: (body: RunBody) =>
      apiFetch<ExecResult>('/api/run', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
  });

  const onSubmit = async () => {
    if (!pcId.trim() || !script.trim()) return;
    const body: RunBody = {
      pc_id: pcId.trim(),
      shell,
      script,
      timeout_secs: timeout,
      run_as: runAs,
    };
    if (jobId.trim()) body.job_id = jobId.trim();

    // Ad-hoc run executes arbitrary script on the target with no undo —
    // confirm the pc / shell / run_as before sending. run_as=system runs
    // as SYSTEM, so the summary spells out which privilege level it lands on.
    // The high-privilege levels (system / system_gui) get danger styling
    // (red confirm, Cancel auto-focused) so an accidental Enter doesn't
    // fire a SYSTEM script.
    const ok = await confirm({
      title: t('confirm.title', { pcId: body.pc_id }),
      description: t('confirm.summary', { shell, runAs }),
      confirmLabel: t('confirm.confirmLabel'),
      cancelLabel: t('confirm.cancelLabel'),
      danger: runAs.startsWith('system'),
    });
    if (!ok) return;

    mut.mutate(body);
  };

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader>
          <CardTitle>{t('title')}</CardTitle>
          <CardDescription>
            <Trans ns="run" i18nKey="description" components={{ code: <code /> }} />
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="grid grid-cols-1 md:grid-cols-5 gap-3">
            <div>
              <Label>{t('fields.pcId')}</Label>
              <PcPicker value={pcId} onChange={setPcId} placeholder={t('placeholders.pcId')} />
            </div>
            <div>
              <Label>{t('fields.shell')}</Label>
              <Select value={shell} onChange={(e) => setShell(e.target.value)}>
                <option value="powershell">powershell</option>
                <option value="pwsh">pwsh</option>
                <option value="cmd">cmd</option>
                <option value="sh">sh</option>
              </Select>
            </div>
            <div>
              <Label>{t('fields.runAs')}</Label>
              <Select value={runAs} onChange={(e) => setRunAs(e.target.value as RunAsValue)}>
                <option value="system">system</option>
                <option value="user">user</option>
                <option value="system_gui">system_gui</option>
              </Select>
            </div>
            <div>
              <Label>{t('fields.timeout')}</Label>
              <Input
                type="number"
                min={1}
                value={timeout}
                onChange={(e) => setTimeout(parseInt(e.target.value, 10) || 60)}
              />
            </div>
            <div>
              <Label>{t('fields.jobId')}</Label>
              <Input value={jobId} onChange={(e) => setJobId(e.target.value)} placeholder={t('placeholders.jobId')} />
            </div>
          </div>
          <div>
            <Label>{t('fields.script')}</Label>
            <Textarea
              value={script}
              onChange={(e) => setScript(e.target.value)}
              placeholder={t('placeholders.script')}
              className="min-h-32"
            />
          </div>
          <Button
            onClick={onSubmit}
            disabled={!canOperate || !pcId.trim() || !script.trim() || mut.isPending}
            title={canOperate ? undefined : t('rbac.operatorRequired', { ns: 'common' })}
          >
            {mut.isPending ? <Loader2 className="size-4 animate-spin" /> : <Play className="size-4" />}
            {t('submit')}
          </Button>
          {!canOperate && (
            <p className="text-xs text-muted mt-2">{t('rbac.operatorRequired', { ns: 'common' })}</p>
          )}
        </CardContent>
      </Card>

      {mut.error && <ErrorCard title={t('errorTitle')} error={mut.error} />}
      {mut.isSuccess && (
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">
              {t('result.exitCode')} <ExitCodeBadge code={mut.data.exit_code} skipped={mut.data.skipped} />
            </CardTitle>
            <CardDescription>
              {mut.data.pc_id} · {mut.data.started_at} → {mut.data.finished_at}
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            {/* Mutation variables retain the submitted PC and optional exec_id,
                even when the form changes while waiting for the result. The
                command's manifest id is always adhoc-run, not the job_id input. */}
            <Button asChild>
              <Link to={activityUrl({
                jobId: 'adhoc-run',
                execId: mut.data.exec_id || mut.variables.job_id,
                pcId: mut.variables.pc_id,
              })}>
                {t('viewActivity', { ns: 'common' })}
              </Link>
            </Button>
            <p className="text-xs text-muted">{t('activityHint', { ns: 'common' })}</p>
            {!mut.data.exec_id && !mut.variables.job_id && (
              <p className="text-xs text-muted">{t('result.activityPcOnly')}</p>
            )}
            <div>
              <Label>{t('result.stdout')}</Label>
              <JsonOutput value={mut.data.stdout || t('result.empty')} />
            </div>
            {mut.data.stderr && (
              <div>
                <Label>{t('result.stderr')}</Label>
                <JsonOutput value={mut.data.stderr} className="text-danger" />
              </div>
            )}
          </CardContent>
        </Card>
      )}
    </div>
  );
}
