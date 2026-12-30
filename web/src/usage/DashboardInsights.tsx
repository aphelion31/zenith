// Purpose: How much a dashboard was used, as a button of its toolbar that opens a drawer.
// Caller: upstream's registry of toolbar actions.
// Dependencies: @grafana/ui, /api/dashboards/uid/{uid}/insights.
// Side effects: none, it only reads.
import { useState } from 'react';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert, type Column, Drawer, InteractiveTable, LoadingPlaceholder, Stack, Text, ToolbarButton } from '@grafana/ui';

interface Day {
  day: string;
  views: number;
  queries: number;
  errors: number;
}

interface Look {
  name: string;
  at: string;
  now: boolean;
}

function Insights({ uid }: { uid: string }) {
  const found = useAsync(
    () => getBackendSrv().get<{ days: Day[]; people: Look[] }>(`/api/dashboards/uid/${encodeURIComponent(uid)}/insights`),
    [uid]
  );
  const days: Array<Column<Day>> = [
    { id: 'day', header: t('zenith.insights.day', 'Day') },
    { id: 'views', header: t('zenith.insights.views', 'Views') },
    { id: 'queries', header: t('zenith.insights.queries', 'Queries') },
    { id: 'errors', header: t('zenith.insights.errors', 'Errors') },
  ];
  const people: Array<Column<Look>> = [
    { id: 'name', header: t('zenith.insights.name', 'Name') },
    {
      id: 'at',
      header: t('zenith.insights.last', 'Last viewed'),
      cell: ({ row: { original } }) => (original.now ? t('zenith.insights.now', 'Looking now') : original.at),
    },
  ];

  if (found.loading) {
    return <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />;
  }
  if (!found.value) {
    return <Alert title={t('zenith.insights.failed', 'Could not load the usage')} />;
  }
  return (
    <Stack direction="column" gap={3}>
      <Text element="h4">{t('zenith.insights.month', 'Last 30 days')}</Text>
      {found.value.days.length === 0 ? (
        <Text color="secondary">{t('zenith.insights.none', 'Nothing was counted yet')}</Text>
      ) : (
        <InteractiveTable columns={days} data={found.value.days} getRowId={(one) => one.day} />
      )}
      {/* The server names people only to those who may edit. */}
      {found.value.people.length > 0 && (
        <InteractiveTable columns={people} data={found.value.people} getRowId={(one) => one.name} />
      )}
    </Stack>
  );
}

export function DashboardInsightsButton({ uid }: { uid: string }) {
  const [open, setOpen] = useState(false);
  const title = t('zenith.insights.title', 'Usage insights');

  return (
    <>
      <ToolbarButton icon="chart-line" tooltip={title} aria-label={title} onClick={() => setOpen(true)} />
      {open && (
        <Drawer title={title} size="md" onClose={() => setOpen(false)}>
          <Insights uid={uid} />
        </Drawer>
      )}
    </>
  );
}
