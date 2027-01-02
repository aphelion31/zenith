// Purpose: One issue: its stack trace, occurrences, replay and what may be done with it.
// Caller: the route /issues/:id.
// Dependencies: upstream's page frame, @grafana/ui.
// Side effects: changes the status and assignee, for an editor.
import { css } from '@emotion/css';
import { useState } from 'react';
import { useParams } from 'react-router-dom-v5-compat';
import { useAsyncRetry } from 'react-use';

import { dateTimeFormat, type GrafanaTheme2 } from '@grafana/data';
import { t } from '@grafana/i18n';
import {
  Alert,
  Button,
  Combobox,
  type Column,
  InteractiveTable,
  LinkButton,
  LoadingPlaceholder,
  Stack,
  Text,
  useStyles2,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import { contextSrv } from 'app/core/services/context_srv';

import { changeIssue, type IssueDetail, type Occurrence, readIssue, type Status } from './api';
import { ReplayView } from './ReplayView';
import { statusName, StatusBadges } from './status';

/** A LogQL string. The escapes of JSON are read by it. */
const quoted = (text: string) => JSON.stringify(text);

function explore(issue: IssueDetail, occurrence: Occurrence) {
  const { datasourceUid: uid, selector = '' } = issue;
  const seen = new Date(occurrence.seenAt).getTime();
  const filter = occurrence.sessionId ? ` |= ${quoted(occurrence.sessionId)}` : ` |= "kind=exception"`;
  const panes = {
    a: {
      datasource: uid,
      queries: [{ refId: 'A', datasource: { type: 'loki', uid }, expr: `${selector}${filter}` }],
      range: { from: String(seen - 5 * 60_000), to: String(seen + 5 * 60_000) },
    },
  };
  return `/explore?schemaVersion=1&panes=${encodeURIComponent(JSON.stringify(panes))}`;
}

function Detail({ issue, reload }: { issue: IssueDetail; reload: () => void }) {
  const styles = useStyles2(getStyles);
  const [chosen, setChosen] = useState(0);
  const [busy, setBusy] = useState(false);
  const [replaying, setReplaying] = useState(false);
  const may = contextSrv.hasRole('Editor') || contextSrv.hasRole('Admin');
  const occurrence = issue.occurrences[chosen];

  const change = async (next: { status?: Status; assigneeId?: number | null }) => {
    setBusy(true);
    try {
      await changeIssue(issue.id, next);
      reload();
    } finally {
      setBusy(false);
    }
  };

  const columns: Array<Column<Occurrence & { index: number }>> = [
    {
      id: 'seenAt',
      header: t('zenith.issues.detail.time', 'Time'),
      cell: ({ row: { original } }) => (
        <Button
          fill="text"
          size="sm"
          aria-pressed={original.index === chosen}
          onClick={() => {
            setChosen(original.index);
            setReplaying(false);
          }}
        >
          {dateTimeFormat(original.seenAt)}
        </Button>
      ),
    },
    { id: 'pageUrl', header: t('zenith.issues.detail.page', 'Page'), cell: ({ row: { original } }) => original.pageUrl },
    {
      id: 'browser',
      header: t('zenith.issues.detail.browser', 'Browser'),
      cell: ({ row: { original } }) => original.browser,
    },
    {
      id: 'release',
      header: t('zenith.issues.detail.release', 'Release'),
      cell: ({ row: { original } }) => [original.environment, original.release].filter(Boolean).join(' '),
    },
  ];

  return (
    <Stack direction="column" gap={3}>
      <Stack gap={1} direction="column">
        <Text element="h2" variant="h4">
          {issue.title}
        </Text>
        <Stack gap={2} wrap="wrap" alignItems="center">
          <StatusBadges issue={issue} />
          <Text color="secondary">
            {t('zenith.issues.detail.summary', '{{app}}, events: {{count}}, first {{first}}, last {{last}}', {
              app: issue.app,
              count: issue.count,
              first: dateTimeFormat(issue.firstSeen),
              last: dateTimeFormat(issue.lastSeen),
            })}
          </Text>
        </Stack>
      </Stack>
      <Stack gap={1} wrap="wrap">
        {may &&
          (['resolved', 'ignored', 'open'] as const)
            .filter((status) => status !== issue.status)
            .map((status) => (
              <Button key={status} variant="secondary" disabled={busy} onClick={() => change({ status })}>
                {
                  {
                    resolved: t('zenith.issues.detail.resolve', 'Resolve'),
                    ignored: t('zenith.issues.detail.ignore', 'Ignore'),
                    open: t('zenith.issues.detail.reopen', 'Reopen'),
                  }[status]
                }
              </Button>
            ))}
        {may ? (
          <Combobox
            width={32}
            aria-label={t('zenith.issues.list.assignee', 'Assignee')}
            disabled={busy}
            options={[
              { label: t('zenith.issues.detail.nobody', 'Nobody'), value: 0 },
              ...issue.members.map((member) => ({ label: member.name, value: member.id })),
            ]}
            value={issue.assigneeId ?? 0}
            onChange={(option) => change({ assigneeId: option.value || null })}
          />
        ) : (
          <Text>{issue.assignee ?? statusName(issue.status)}</Text>
        )}
      </Stack>
      {occurrence ? (
        <>
          <Stack gap={1} wrap="wrap">
            {issue.datasourceUid && contextSrv.hasAccessToExplore() && (
              <LinkButton variant="secondary" icon="compass" href={explore(issue, occurrence)}>
                {t('zenith.issues.detail.explore', 'Open in Explore')}
              </LinkButton>
            )}
            {occurrence.sessionId && (
              <Button variant="secondary" icon="play" aria-pressed={replaying} onClick={() => setReplaying(!replaying)}>
                {t('zenith.issues.detail.replay', 'Session replay')}
              </Button>
            )}
          </Stack>
          {replaying && (
            <ReplayView
              key={occurrence.sessionId + occurrence.seenAt}
              session={occurrence.sessionId}
              received={new Date(occurrence.seenAt).getTime()}
              at={new Date(occurrence.happenedAt).getTime()}
            />
          )}
          {/* Text from a browser, which React shows as text alone. */}
          <pre className={styles.stack}>{occurrence.stacktrace}</pre>
          <InteractiveTable
            columns={columns}
            data={issue.occurrences.map((one, index) => ({ ...one, index }))}
            getRowId={(one) => String(one.index)}
          />
        </>
      ) : (
        <Text color="secondary">
          {t('zenith.issues.detail.expired', 'Occurrences are kept for 30 days, these are gone')}
        </Text>
      )}
    </Stack>
  );
}

export default function IssuePage() {
  const { id = '' } = useParams<{ id: string }>();
  const found = useAsyncRetry(() => readIssue(id), [id]);
  return (
    <Page navId="issues">
      <Page.Contents>
        {found.loading && !found.value && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.issues.detail.failed', 'Could not load the issue')} />}
        {found.value && <Detail issue={found.value} reload={found.retry} />}
      </Page.Contents>
    </Page>
  );
}

const getStyles = (theme: GrafanaTheme2) => ({
  stack: css({ maxHeight: 400, overflow: 'auto', margin: 0, whiteSpace: 'pre', fontSize: theme.typography.size.sm }),
});
