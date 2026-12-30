// Purpose: Writing a new report or changing one.
// Caller: the routes /reports/new and /reports/edit/:id.
// Dependencies: upstream's page frame and dashboard picker, @grafana/ui.
// Side effects: saves a report, sends a test mail.
import { useState } from 'react';
import { useParams } from 'react-router-dom-v5-compat';
import { useAsync } from 'react-use';

import { rangeUtil } from '@grafana/data';
import { t } from '@grafana/i18n';
import { locationService } from '@grafana/runtime';
import {
  Alert,
  Button,
  Checkbox,
  Combobox,
  Field,
  FieldSet,
  Input,
  LinkButton,
  LoadingPlaceholder,
  MultiCombobox,
  RadioButtonGroup,
  Stack,
  Switch,
  TextArea,
  TimeZonePicker,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import { DashboardPicker } from 'app/core/components/Select/DashboardPicker';

import { emptyReport, readReport, type ReportItem, type ReportSpec, saveReport, sendTest } from './api';
import { frequencyName } from './ReportsPage';

const FREQUENCIES = ['never', 'once', 'hourly', 'daily', 'weekly', 'monthly', 'custom'];

/** `datetime-local` holds no zone, the server wants an instant. */
const toInstant = (local: string) => (local ? new Date(local).toISOString() : '');
const toLocal = (instant: string) => {
  const date = new Date(instant);
  if (!instant || Number.isNaN(date.getTime())) {
    return '';
  }
  return new Date(date.getTime() - date.getTimezoneOffset() * 60000).toISOString().slice(0, 16);
};

/** `name=value` lines, a name given twice holds both values. */
function toVariables(text: string): ReportItem['reportVariables'] {
  const found: Record<string, string[]> = {};
  for (const line of text.split('\n')) {
    const at = line.indexOf('=');
    if (at > 0) {
      (found[line.slice(0, at).trim()] ??= []).push(line.slice(at + 1).trim());
    }
  }
  return found;
}

const fromVariables = (set: ReportItem['reportVariables']) =>
  Object.entries(set ?? {})
    .flatMap(([name, value]) => [value].flat().map((one) => `${name}=${one}`))
    .join('\n');

function ReportForm({ id, initial }: { id?: string; initial: ReportSpec }) {
  const [report, setReport] = useState<ReportSpec>(initial);
  const [busy, setBusy] = useState(false);
  const change = (part: Partial<ReportSpec>) => setReport((old) => ({ ...old, ...part }));
  const schedule = report.schedule;
  const when = (part: Partial<ReportSpec['schedule']>) => change({ schedule: { ...schedule, ...part } });
  const options = report.options;
  const choose = (part: Partial<ReportSpec['options']>) => change({ options: { ...options, ...part } });
  const item = (at: number, part: Partial<ReportItem>) =>
    change({ dashboards: report.dashboards.map((one, i) => (i === at ? { ...one, ...part } : one)) });
  const range = options.timeRange ?? { from: 'now-7d', to: 'now' };

  const run = async (action: () => Promise<unknown>) => {
    setBusy(true);
    try {
      await action();
    } finally {
      setBusy(false);
    }
  };

  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        run(async () => {
          await saveReport(id, report);
          locationService.push('/reports');
        });
      }}
    >
      <FieldSet label={t('zenith.reports.edit.dashboards', 'Dashboards')}>
        {report.dashboards.map((one, at) => (
          <Stack key={`${at}/${report.dashboards.length}`} alignItems="flex-start">
            <Field label={t('zenith.reports.edit.dashboard', 'Dashboard')}>
              <DashboardPicker
                value={one.dashboard.uid}
                onChange={(picked) =>
                  item(at, { dashboard: { uid: picked?.uid ?? '', name: picked?.name ?? '' } })
                }
              />
            </Field>
            <Field
              label={t('zenith.reports.edit.variables', 'Variables')}
              description={t('zenith.reports.edit.variables-help', 'One name=value per line')}
            >
              <TextArea
                rows={2}
                defaultValue={fromVariables(one.reportVariables)}
                onChange={(event) => item(at, { reportVariables: toVariables(event.currentTarget.value) })}
              />
            </Field>
            <Button
              type="button"
              variant="secondary"
              icon="trash-alt"
              aria-label={t('zenith.reports.edit.remove-dashboard', 'Remove dashboard')}
              onClick={() => change({ dashboards: report.dashboards.filter((_, i) => i !== at) })}
            />
          </Stack>
        ))}
        <Button
          type="button"
          variant="secondary"
          icon="plus"
          disabled={report.dashboards.length >= 10}
          onClick={() => change({ dashboards: [...report.dashboards, { dashboard: { uid: '', name: '' } }] })}
        >
          {t('zenith.reports.edit.add-dashboard', 'Add dashboard')}
        </Button>
        <Stack>
          <Field label={t('zenith.reports.edit.from', 'Time range from')}>
            <Input
              value={range.from}
              invalid={!rangeUtil.isValidTimeSpan(range.from)}
              onChange={(event) => choose({ timeRange: { ...range, from: event.currentTarget.value } })}
            />
          </Field>
          <Field label={t('zenith.reports.edit.to', 'Time range to')}>
            <Input
              value={range.to}
              onChange={(event) => choose({ timeRange: { ...range, to: event.currentTarget.value } })}
            />
          </Field>
        </Stack>
      </FieldSet>

      <FieldSet label={t('zenith.reports.edit.mail', 'Mail')}>
        <Field label={t('zenith.reports.edit.name', 'Name')} required>
          <Input value={report.name} required onChange={(e) => change({ name: e.currentTarget.value })} />
        </Field>
        <Field
          label={t('zenith.reports.edit.recipients', 'Recipients')}
          description={t('zenith.reports.edit.recipients-help', 'Mail addresses separated by commas')}
        >
          <Input value={report.recipients} onChange={(e) => change({ recipients: e.currentTarget.value })} />
        </Field>
        <Field label={t('zenith.reports.edit.reply-to', 'Reply to')}>
          <Input value={report.replyTo} onChange={(e) => change({ replyTo: e.currentTarget.value })} />
        </Field>
        <Field label={t('zenith.reports.edit.subject', 'Subject')}>
          <Input value={report.subject} onChange={(e) => change({ subject: e.currentTarget.value })} />
        </Field>
        <Field label={t('zenith.reports.edit.message', 'Message')}>
          <TextArea rows={4} value={report.message} onChange={(e) => change({ message: e.currentTarget.value })} />
        </Field>
        <Field label={t('zenith.reports.edit.link', 'Include a link to each dashboard')}>
          <Switch
            value={report.enableDashboardUrl}
            onChange={(e) => change({ enableDashboardUrl: e.currentTarget.checked })}
          />
        </Field>
        {report.urls.map((link, at) => (
          <Stack key={at}>
            <Input
              aria-label={t('zenith.reports.edit.link-title', 'Link title')}
              placeholder={t('zenith.reports.edit.link-title', 'Link title')}
              value={link.title}
              onChange={(e) =>
                change({ urls: report.urls.map((u, i) => (i === at ? { ...u, title: e.currentTarget.value } : u)) })
              }
            />
            <Input
              aria-label={t('zenith.reports.edit.link-url', 'Link address')}
              placeholder="https://"
              value={link.url}
              onChange={(e) =>
                change({ urls: report.urls.map((u, i) => (i === at ? { ...u, url: e.currentTarget.value } : u)) })
              }
            />
            <Button
              type="button"
              variant="secondary"
              icon="trash-alt"
              aria-label={t('zenith.reports.edit.remove-link', 'Remove link')}
              onClick={() => change({ urls: report.urls.filter((_, i) => i !== at) })}
            />
          </Stack>
        ))}
        <Button
          type="button"
          variant="secondary"
          icon="plus"
          onClick={() => change({ urls: [...report.urls, { title: '', url: '' }] })}
        >
          {t('zenith.reports.edit.add-link', 'Add link')}
        </Button>
      </FieldSet>

      <FieldSet label={t('zenith.reports.edit.attachments', 'Attachments')}>
        <Field label={t('zenith.reports.edit.formats', 'Formats')}>
          <MultiCombobox
            value={report.formats}
            options={[
              { value: 'pdf', label: 'PDF' },
              { value: 'csv', label: 'CSV' },
              { value: 'image', label: t('zenith.reports.edit.image', 'Image in the mail') },
            ]}
            onChange={(picked) => change({ formats: picked.map((one) => one.value) })}
          />
        </Field>
        <Field label={t('zenith.reports.edit.layout', 'Layout')}>
          <RadioButtonGroup
            value={options.layout || 'grid'}
            options={[
              { value: 'grid', label: t('zenith.reports.edit.grid', 'Grid') },
              { value: 'simple', label: t('zenith.reports.edit.simple', 'Simple') },
            ]}
            onChange={(layout) => choose({ layout })}
          />
        </Field>
        <Field label={t('zenith.reports.edit.orientation', 'Orientation')}>
          <RadioButtonGroup
            value={options.orientation || 'landscape'}
            options={[
              { value: 'landscape', label: t('zenith.reports.edit.landscape', 'Landscape') },
              { value: 'portrait', label: t('zenith.reports.edit.portrait', 'Portrait') },
            ]}
            onChange={(orientation) => choose({ orientation })}
          />
        </Field>
        <Field label={t('zenith.reports.edit.sharpness', 'Sharpness')}>
          <RadioButtonGroup
            value={report.scaleFactor || 1}
            options={[1, 2, 3].map((value) => ({ value, label: `${value}x` }))}
            onChange={(scaleFactor) => change({ scaleFactor })}
          />
        </Field>
        <Field label={t('zenith.reports.edit.encoding', 'CSV encoding')}>
          <RadioButtonGroup
            value={options.csvEncoding || 'utf-8'}
            options={[
              { value: 'utf-8', label: 'UTF-8' },
              { value: 'utf-16le', label: 'UTF-16LE' },
            ]}
            onChange={(csvEncoding) => choose({ csvEncoding })}
          />
        </Field>
        <Checkbox
          label={t('zenith.reports.edit.combine', 'One PDF for all dashboards')}
          checked={Boolean(options.pdfCombineOneFile)}
          onChange={(e) => choose({ pdfCombineOneFile: e.currentTarget.checked })}
        />
        <Checkbox
          label={t('zenith.reports.edit.show-variables', 'Show variable values in the PDF')}
          checked={Boolean(options.pdfShowTemplateVariables)}
          onChange={(e) => choose({ pdfShowTemplateVariables: e.currentTarget.checked })}
        />
      </FieldSet>

      <FieldSet label={t('zenith.reports.edit.schedule', 'Schedule')}>
        <Field label={t('zenith.reports.edit.frequency', 'Frequency')}>
          <Combobox
            value={schedule.frequency || 'never'}
            options={FREQUENCIES.map((value) => ({ value, label: frequencyName(value) }))}
            onChange={(picked) => when({ frequency: picked.value })}
          />
        </Field>
        {schedule.frequency === 'custom' && (
          <Stack>
            <Field label={t('zenith.reports.edit.every', 'Every')}>
              <Input
                type="number"
                min={1}
                max={1000}
                value={schedule.intervalAmount || 1}
                onChange={(e) => when({ intervalAmount: Number(e.currentTarget.value) })}
              />
            </Field>
            <Field label={t('zenith.reports.edit.unit', 'Unit')}>
              <Combobox
                value={schedule.intervalFrequency || 'days'}
                options={[
                  { value: 'hours', label: t('zenith.reports.edit.hours', 'Hours') },
                  { value: 'days', label: t('zenith.reports.edit.days', 'Days') },
                  { value: 'weeks', label: t('zenith.reports.edit.weeks', 'Weeks') },
                  { value: 'months', label: t('zenith.reports.edit.months', 'Months') },
                ]}
                onChange={(picked) => when({ intervalFrequency: picked.value })}
              />
            </Field>
          </Stack>
        )}
        {schedule.frequency !== 'never' && schedule.frequency !== '' && (
          <>
            <Field label={t('zenith.reports.edit.start', 'First send')} required>
              <Input
                type="datetime-local"
                required
                value={toLocal(schedule.startDate)}
                onChange={(e) => when({ startDate: toInstant(e.currentTarget.value) })}
              />
            </Field>
            <Field label={t('zenith.reports.edit.end', 'Last send')}>
              <Input
                type="datetime-local"
                value={toLocal(schedule.endDate)}
                onChange={(e) => when({ endDate: toInstant(e.currentTarget.value) })}
              />
            </Field>
            <Field label={t('zenith.reports.edit.zone', 'Time zone')}>
              <TimeZonePicker value={schedule.timeZone || 'UTC'} onChange={(zone) => when({ timeZone: zone || '' })} />
            </Field>
            <Checkbox
              label={t('zenith.reports.edit.workdays', 'Workdays only')}
              checked={schedule.workdaysOnly}
              onChange={(e) => when({ workdaysOnly: e.currentTarget.checked })}
            />
            {schedule.frequency === 'monthly' && (
              <Checkbox
                label={t('zenith.reports.edit.last-day', 'Send on the last day of the month')}
                checked={schedule.dayOfMonth === 'last'}
                onChange={(e) => when({ dayOfMonth: e.currentTarget.checked ? 'last' : '' })}
              />
            )}
          </>
        )}
        <Field label={t('zenith.reports.edit.paused', 'Paused')}>
          <Switch
            value={report.state === 'paused'}
            onChange={(e) => change({ state: e.currentTarget.checked ? 'paused' : '' })}
          />
        </Field>
      </FieldSet>

      <Stack>
        <Button type="submit" disabled={busy}>
          {t('zenith.common.save', 'Save')}
        </Button>
        <Button type="button" variant="secondary" disabled={busy} onClick={() => run(() => sendTest(report))}>
          {t('zenith.reports.edit.test', 'Send test mail')}
        </Button>
        <LinkButton href="/reports" variant="secondary" fill="outline">
          {t('zenith.common.cancel', 'Cancel')}
        </LinkButton>
      </Stack>
    </form>
  );
}

export default function ReportEditPage() {
  const { id } = useParams<{ id: string }>();
  const found = useAsync(async () => (id ? readReport(id) : emptyReport()), [id]);
  const title = id ? t('zenith.reports.edit.title', 'Edit report') : t('zenith.reports.list.new', 'New report');

  return (
    <Page navId="reports" pageNav={{ text: title }}>
      <Page.Contents>
        {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.reports.edit.failed', 'Could not load the report')} />}
        {found.value && <ReportForm id={id} initial={{ ...emptyReport(), ...found.value }} />}
      </Page.Contents>
    </Page>
  );
}
