// Purpose: The Git repositories dashboards are read from, and the connections to Git hosts.
// Caller: the route /admin/git-sync.
// Dependencies: upstream's page frame, /api/git-sync, /api/git-connections.
// Side effects: adds, changes, reads and removes repositories and connections.
import { useState } from 'react';
import { useAsyncRetry } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert, Button, LoadingPlaceholder, Stack } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

import { type FieldSpec, FormModal, Section, type Values } from '../common/Section';

interface Repository {
  id: number;
  url: string;
  path: string;
  folder: string;
  interval_minutes: number;
  last_run: string | null;
  last_result: string;
  kind: string;
  branch: string;
}

interface Connection {
  name: string;
  type: string;
  url: string;
}

const load = async () => {
  const [repositories, connections] = await Promise.all([
    getBackendSrv().get<Repository[]>('/api/git-sync'),
    getBackendSrv().get<Connection[]>('/api/git-connections'),
  ]);
  return { repositories, connections };
};

type Editing = { what: 'repository'; old?: Repository } | { what: 'connection' };

export default function GitSyncPage() {
  const found = useAsyncRetry(load, []);
  const [editing, setEditing] = useState<Editing>();
  const old = editing?.what === 'repository' ? editing.old : undefined;

  const forms: Record<Editing['what'], { title: string; inputs: FieldSpec[] }> = {
    repository: {
      title: t('zenith.git.repository', 'Repository'),
      inputs: [
        {
          key: 'kind',
          label: t('zenith.git.kind', 'Type'),
          fixed: Boolean(old),
          options: [
            { value: 'git', label: t('zenith.git.kind-git', 'Git or archive address') },
            { value: 'github', label: 'GitHub' },
            { value: 'local', label: t('zenith.git.kind-local', 'Folder of the server') },
          ],
        },
        { key: 'url', label: t('zenith.git.url', 'Address'), required: true, fixed: Boolean(old) },
        { key: 'branch', label: t('zenith.git.branch', 'Branch') },
        { key: 'token', label: t('zenith.git.token', 'Access token'), kind: 'password' },
        { key: 'path', label: t('zenith.git.path', 'Folder in the repository') },
        { key: 'folder', label: t('zenith.git.folder', 'Put dashboards into the folder') },
        { key: 'interval_minutes', label: t('zenith.git.interval', 'Read every, in minutes'), required: true },
      ],
    },
    connection: {
      title: t('zenith.git.connection', 'Connection'),
      inputs: [
        { key: 'name', label: t('zenith.git.name', 'Name'), required: true },
        {
          key: 'type',
          label: t('zenith.git.kind', 'Type'),
          options: [
            { value: 'github', label: 'GitHub' },
            { value: 'githubOAuth', label: 'GitHub OAuth' },
            { value: 'gitOAuth', label: 'Git OAuth' },
          ],
        },
        { key: 'url', label: t('zenith.git.url', 'Address'), required: true },
        { key: 'token', label: t('zenith.git.token', 'Access token'), kind: 'password' },
        { key: 'clientId', label: t('zenith.git.client-id', 'Client ID') },
        { key: 'clientSecret', label: t('zenith.git.client-secret', 'Client secret'), kind: 'password' },
        { key: 'authorizeUrl', label: t('zenith.git.authorize-url', 'Authorize address') },
        { key: 'tokenUrl', label: t('zenith.git.token-url', 'Token address') },
        { key: 'scope', label: t('zenith.git.scope', 'Scope') },
      ],
    },
  };

  const save = async (values: Values) => {
    if (editing?.what === 'connection') {
      await getBackendSrv().post('/api/git-connections', { type: 'github', ...values });
    } else {
      const body = { ...values, interval_minutes: Number(values.interval_minutes) };
      if (old) {
        await getBackendSrv().put(`/api/git-sync/${old.id}`, body);
      } else {
        await getBackendSrv().post('/api/git-sync', body);
      }
    }
    found.retry();
  };

  const authorize = async (name: string) => {
    const { url } = await getBackendSrv().get<{ url: string }>(
      `/api/git-connections/${encodeURIComponent(name)}/authorize`
    );
    window.location.assign(url);
  };

  return (
    <Page
      navId="git-sync"
      subTitle={t('zenith.git.about', 'Dashboard files of a repository are read on a schedule. The repository wins.')}
    >
      <Page.Contents>
        {found.loading && !found.value && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.git.failed', 'Could not load the repositories')} />}
        {found.value && (
          <Stack direction="column" gap={4}>
            <Section
              title={t('zenith.git.repositories', 'Repositories')}
              add={t('zenith.git.add', 'Add repository')}
              empty={t('zenith.git.none', 'No repository is read yet')}
              rows={found.value.repositories}
              rowId={(row) => row.url}
              columns={[
                ['url', t('zenith.git.url', 'Address'), (row) => row.url],
                ['folder', t('zenith.git.folder', 'Put dashboards into the folder'), (row) => row.folder],
                [
                  'last',
                  t('zenith.git.last', 'Last read'),
                  (row) => (row.last_run ? `${row.last_run}: ${row.last_result}` : ''),
                ],
              ]}
              onAdd={() => setEditing({ what: 'repository' })}
              onDelete={async (row) => {
                await getBackendSrv().delete(`/api/git-sync/${row.id}`);
                found.retry();
              }}
              actions={(row) => (
                <>
                  <Button
                    variant="secondary"
                    size="sm"
                    icon="sync"
                    onClick={async () => {
                      await getBackendSrv().post(`/api/git-sync/${row.id}/jobs`, { action: 'pull' });
                      found.retry();
                    }}
                  >
                    {t('zenith.git.pull', 'Pull')}
                  </Button>
                  <Button
                    variant="secondary"
                    size="sm"
                    icon="pen"
                    aria-label={t('zenith.common.edit', 'Edit')}
                    onClick={() => setEditing({ what: 'repository', old: row })}
                  />
                </>
              )}
            />
            <Section
              title={t('zenith.git.connections', 'Connections')}
              add={t('zenith.git.add-connection', 'Add connection')}
              empty={t('zenith.git.no-connections', 'No connection yet')}
              rows={found.value.connections}
              rowId={(row) => row.name}
              columns={[
                ['name', t('zenith.git.name', 'Name'), (row) => row.name],
                ['type', t('zenith.git.kind', 'Type'), (row) => row.type],
                ['url', t('zenith.git.url', 'Address'), (row) => row.url],
              ]}
              onAdd={() => setEditing({ what: 'connection' })}
              onDelete={async (row) => {
                await getBackendSrv().delete(`/api/git-connections/${encodeURIComponent(row.name)}`);
                found.retry();
              }}
              actions={(row) =>
                row.type.endsWith('OAuth') && (
                  <Button variant="secondary" size="sm" onClick={() => authorize(row.name)}>
                    {t('zenith.git.authorize', 'Authorize')}
                  </Button>
                )
              }
            />
          </Stack>
        )}
        {editing && (
          <FormModal
            {...forms[editing.what]}
            initial={
              old
                ? {
                    kind: old.kind,
                    url: old.url,
                    branch: old.branch,
                    path: old.path,
                    folder: old.folder,
                    interval_minutes: String(old.interval_minutes),
                  }
                : { interval_minutes: '5' }
            }
            onSave={save}
            onDismiss={() => setEditing(undefined)}
          />
        )}
      </Page.Contents>
    </Page>
  );
}
