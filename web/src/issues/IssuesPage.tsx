// Purpose: The errors of the apps, grouped, and where they are read from.
// Caller: the route /issues.
// Dependencies: upstream's page frame and data source picker, @grafana/ui.
// Side effects: saves the source, for an admin.
import { useState } from 'react';
import { useAsyncRetry, useDebounce } from 'react-use';

import { dateTimeFormat } from '@grafana/data';
import { t } from '@grafana/i18n';
import { DataSourcePicker } from '@grafana/runtime';
import {
  Alert,
  Button,
  Collapse,
  Combobox,
  type Column,
  EmptyState,
  Field,
  FilterInput,
  Input,
  InteractiveTable,
  LoadingPlaceholder,
  RadioButtonGroup,
  Stack,
  TextLink,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import { contextSrv } from 'app/core/services/context_srv';

import { type Filter, type Issue, listIssues, readSource, saveSource, type Source } from './api';
import { statusName, StatusBadges } from './status';

function SourceForm({ initial, onSaved }: { initial: Source; onSaved: () => void }) {
  const [uid, setUid] = useState(initial.datasourceUid);
  const [selector, setSelector] = useState(initial.selector);
  const [busy, setBusy] = useState(false);
  return (
    <form
      onSubmit={async (event) => {
        event.preventDefault();
        setBusy(true);
        try {
          await saveSource(uid, selector);
          onSaved();
        } finally {
          setBusy(false);
        }
      }}
    >
      {initial.lastError && (
        <Alert title={t('zenith.issues.source.failed', 'The last read failed')}>{initial.lastError}</Alert>
      )}
      <Field label={t('zenith.issues.source.datasource', 'Loki data source')} noMargin={false}>
        <DataSourcePicker type="loki" current={uid || null} onChange={(found) => setUid(found.uid)} width={40} />
      </Field>
      <Field
        label={t('zenith.issues.source.selector', 'Stream selector')}
        description={t('zenith.issues.source.selector-help', 'The streams the browser apps write to')}
      >
        <Input width={40} value={selector} onChange={(e) => setSelector(e.currentTarget.value)} />
      </Field>
      <Button type="submit" disabled={busy || !uid}>
        {t('zenith.common.save', 'Save')}
      </Button>
    </form>
  );
}

function SourceSettings({ open, onSaved }: { open: boolean; onSaved: () => void }) {
  const source = useAsyncRetry(readSource, []);
  const [shown, setShown] = useState(open);
  return (
    <Collapse
      label={t('zenith.issues.source.title', 'Where errors are read from')}
      isOpen={shown}
      onToggle={() => setShown(!shown)}
    >
      {source.value && (
        <SourceForm
          initial={source.value}
          onSaved={() => {
            source.retry();
            onSaved();
          }}
        />
      )}
    </Collapse>
  );
}

export default function IssuesPage() {
  const [filter, setFilter] = useState<Filter>({ status: 'open', app: '', q: '', page: 0 });
  const [typed, setTyped] = useState('');
  const change = (next: Partial<Filter>) => setFilter((old) => ({ ...old, page: 0, ...next }));
  useDebounce(() => change({ q: typed }), 300, [typed]);
  const found = useAsyncRetry(() => listIssues(filter), [filter]);
  const value = found.value;

  const columns: Array<Column<Issue>> = [
    {
      id: 'title',
      header: t('zenith.issues.list.error', 'Error'),
      cell: ({ row: { original } }) => (
        <TextLink href={`/issues/${original.id}`} inline={false}>
          {original.title}
        </TextLink>
      ),
    },
    { id: 'app', header: t('zenith.issues.list.app', 'App'), cell: ({ row: { original } }) => original.app },
    {
      id: 'status',
      header: t('zenith.issues.list.status', 'Status'),
      cell: ({ row: { original } }) => <StatusBadges issue={original} />,
    },
    { id: 'count', header: t('zenith.issues.list.count', 'Events'), cell: ({ row: { original } }) => original.count },
    {
      id: 'lastSeen',
      header: t('zenith.issues.list.last-seen', 'Last seen'),
      cell: ({ row: { original } }) => dateTimeFormat(original.lastSeen),
    },
    {
      id: 'assignee',
      header: t('zenith.issues.list.assignee', 'Assignee'),
      cell: ({ row: { original } }) => original.assignee ?? '',
    },
  ];

  const statuses = [
    ...(['open', 'resolved', 'ignored'] as const).map((status) => ({ label: statusName(status), value: status })),
    { label: t('zenith.issues.list.all', 'All'), value: '' as const },
  ];

  return (
    <Page navId="issues">
      <Page.Contents>
        <Stack direction="column" gap={2}>
          {contextSrv.hasRole('Admin') && value && (
            <SourceSettings open={!value.configured} onSaved={found.retry} />
          )}
          <Stack gap={2} wrap="wrap">
            <FilterInput
              placeholder={t('zenith.issues.list.search', 'Search errors')}
              value={typed}
              onChange={setTyped}
              width={40}
            />
            <Combobox
              width={24}
              aria-label={t('zenith.issues.list.app', 'App')}
              options={[
                { label: t('zenith.issues.list.all-apps', 'All apps'), value: '' },
                ...(value?.apps ?? []).map((app) => ({ label: app, value: app })),
              ]}
              value={filter.app}
              onChange={(option) => change({ app: option.value })}
            />
            <RadioButtonGroup options={statuses} value={filter.status} onChange={(status) => change({ status })} />
            <Button
              variant="secondary"
              fill={filter.assignee ? 'solid' : 'outline'}
              aria-pressed={Boolean(filter.assignee)}
              onClick={() => change({ assignee: filter.assignee ? undefined : contextSrv.user.id })}
            >
              {t('zenith.issues.list.mine', 'Assigned to me')}
            </Button>
          </Stack>
          {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
          {found.error && <Alert title={t('zenith.issues.list.failed', 'Could not load the issues')} />}
          {value &&
            (value.issues.length === 0 ? (
              <EmptyState
                variant="not-found"
                message={
                  value.configured
                    ? t('zenith.issues.list.none', 'No issues match')
                    : t('zenith.issues.list.not-configured', 'No data source is chosen to read errors from')
                }
              />
            ) : (
              <InteractiveTable columns={columns} data={value.issues} getRowId={(issue) => String(issue.id)} />
            ))}
          {value && (filter.page > 0 || value.more) && (
            <Stack gap={1}>
              <Button variant="secondary" disabled={filter.page === 0} onClick={() => change({ page: filter.page - 1 })}>
                {t('zenith.issues.list.newer', 'Newer')}
              </Button>
              <Button variant="secondary" disabled={!value.more} onClick={() => change({ page: filter.page + 1 })}>
                {t('zenith.issues.list.older', 'Older')}
              </Button>
            </Stack>
          )}
        </Stack>
      </Page.Contents>
    </Page>
  );
}
