// Purpose: The list of reports.
// Caller: the route /reports.
// Dependencies: upstream's page frame, @grafana/ui.
// Side effects: removes and sends reports.
import { useState } from 'react';
import { useAsyncRetry } from 'react-use';

import { dateTimeFormat } from '@grafana/data';
import { t } from '@grafana/i18n';
import {
  Alert,
  Badge,
  Button,
  ConfirmModal,
  EmptyState,
  type Column,
  InteractiveTable,
  LinkButton,
  LoadingPlaceholder,
  Stack,
  TextLink,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import PageActionBar from 'app/core/components/PageActionBar/PageActionBar';

import { listReports, removeReport, type Report, sendNow } from './api';

export const frequencyName = (frequency: string) =>
  ({
    '': t('zenith.reports.frequency.never', 'Never'),
    never: t('zenith.reports.frequency.never', 'Never'),
    once: t('zenith.reports.frequency.once', 'Once'),
    hourly: t('zenith.reports.frequency.hourly', 'Hourly'),
    daily: t('zenith.reports.frequency.daily', 'Daily'),
    weekly: t('zenith.reports.frequency.weekly', 'Weekly'),
    monthly: t('zenith.reports.frequency.monthly', 'Monthly'),
    custom: t('zenith.reports.frequency.custom', 'Custom'),
  })[frequency] ?? frequency;

export default function ReportsPage() {
  const reports = useAsyncRetry(listReports, []);
  const [search, setSearch] = useState('');
  const [doomed, setDoomed] = useState<Report>();
  const found = (reports.value ?? []).filter((report) => report.name.toLowerCase().includes(search.toLowerCase()));

  const columns: Array<Column<Report>> = [
    {
      id: 'name',
      header: t('zenith.reports.list.name', 'Name'),
      cell: ({ row: { original } }) => (
        <TextLink href={`/reports/edit/${original.id}`} inline={false}>
          {original.name}
        </TextLink>
      ),
    },
    {
      id: 'dashboards',
      header: t('zenith.reports.list.dashboards', 'Dashboards'),
      cell: ({ row: { original } }) => original.dashboards.map((item) => item.dashboard.name).join(', '),
    },
    {
      id: 'recipients',
      header: t('zenith.reports.list.recipients', 'Recipients'),
      cell: ({ row: { original } }) => original.recipients,
    },
    {
      id: 'schedule',
      header: t('zenith.reports.list.schedule', 'Schedule'),
      cell: ({ row: { original } }) =>
        original.state === 'paused' ? (
          <Badge color="orange" text={t('zenith.reports.list.paused', 'Paused')} />
        ) : (
          frequencyName(original.schedule.frequency)
        ),
    },
    {
      id: 'updated',
      header: t('zenith.reports.list.updated', 'Updated'),
      cell: ({ row: { original } }) => dateTimeFormat(original.updated),
    },
    {
      id: 'actions',
      header: '',
      disableGrow: true,
      cell: ({ row: { original } }) => (
        <Stack gap={1} wrap="nowrap">
          <Button
            variant="secondary"
            size="sm"
            icon="envelope"
            tooltip={t('zenith.reports.list.send', 'Send now')}
            aria-label={t('zenith.reports.list.send', 'Send now')}
            onClick={() => sendNow(original.id)}
          />
          <Button
            variant="destructive"
            size="sm"
            icon="trash-alt"
            aria-label={t('zenith.reports.list.delete', 'Delete')}
            onClick={() => setDoomed(original)}
          />
        </Stack>
      ),
    },
  ];

  return (
    <Page
      navId="reports"
      actions={
        <Stack gap={1}>
          <LinkButton href="/reports/settings" variant="secondary" icon="cog">
            {t('zenith.reports.list.settings', 'Settings')}
          </LinkButton>
          <LinkButton href="/reports/new" icon="plus">
            {t('zenith.reports.list.new', 'New report')}
          </LinkButton>
        </Stack>
      }
    >
      <Page.Contents>
        {reports.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {reports.error && <Alert title={t('zenith.reports.list.failed', 'Could not load the reports')} />}
        {reports.value &&
          (reports.value.length === 0 ? (
            <EmptyState variant="call-to-action" message={t('zenith.reports.list.none', 'There are no reports yet')}>
              {t('zenith.reports.list.tip', 'A report mails dashboards to people on a schedule.')}
            </EmptyState>
          ) : (
            <>
              <PageActionBar searchQuery={search} setSearchQuery={setSearch} />
              {found.length === 0 ? (
                <EmptyState variant="not-found" message={t('zenith.reports.list.not-found', 'No reports found')} />
              ) : (
                <InteractiveTable columns={columns} data={found} getRowId={(report) => String(report.id)} />
              )}
            </>
          ))}
        <ConfirmModal
          isOpen={Boolean(doomed)}
          title={t('zenith.reports.list.delete-title', 'Delete report')}
          body={t('zenith.reports.list.delete-body', 'Are you sure you want to delete {{name}}?', {
            name: doomed?.name,
          })}
          confirmText={t('zenith.reports.list.delete', 'Delete')}
          onDismiss={() => setDoomed(undefined)}
          onConfirm={async () => {
            if (doomed) {
              await removeReport(doomed.id);
              setDoomed(undefined);
              reports.retry();
            }
          }}
        />
      </Page.Contents>
    </Page>
  );
}
