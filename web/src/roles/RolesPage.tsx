// Purpose: Custom roles: creating, deleting and saying who holds them. What the basic roles keep.
// Caller: the route /admin/roles.
// Dependencies: upstream's page frame, /api/access-control/roles, the lists of users and teams.
// Side effects: creates, assigns and deletes roles, changes and resets basic roles.
import { useState } from 'react';
import { useAsync, useAsyncRetry } from 'react-use';

import { t } from '@grafana/i18n';
import { config, getBackendSrv } from '@grafana/runtime';
import { Alert, Button, ConfirmModal, Field, LoadingPlaceholder, Modal, MultiCombobox, Stack, Text } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

import { FormModal, Section, type Values } from '../common/Section';

interface Role {
  uid: string;
  name: string;
  displayName: string;
  description: string;
  global: boolean;
  permissions: Array<{ action: string; scope: string }>;
}

type Holders = Record<'users' | 'service_accounts' | 'teams', number[]>;

const at = (uid: string) => `/api/access-control/roles/${encodeURIComponent(uid)}`;

const load = () => getBackendSrv().get<Role[]>('/api/access-control/roles');

const loadPeople = async () => {
  const [users, accounts, teams] = await Promise.all([
    getBackendSrv().get<Array<{ userId: number; login: string }>>('/api/org/users/lookup'),
    getBackendSrv().get<{ serviceAccounts: Array<{ id: number; name: string }> }>(
      '/api/serviceaccounts/search?perpage=1000'
    ),
    getBackendSrv().get<{ teams: Array<{ id: number; name: string }> }>('/api/teams/search?perpage=1000'),
  ]);
  const services = new Set(accounts.serviceAccounts.map((account) => account.id));
  return {
    users: users.filter((user) => !services.has(user.userId)).map((u) => ({ value: u.userId, label: u.login })),
    service_accounts: accounts.serviceAccounts.map((a) => ({ value: a.id, label: a.name })),
    teams: teams.teams.map((team) => ({ value: team.id, label: team.name })),
  };
};

function AssignModal({ role, onDismiss }: { role: Role; onDismiss: () => void }) {
  const [picked, setPicked] = useState<Holders>();
  const [busy, setBusy] = useState(false);
  const found = useAsync(async () => {
    const [people, holders] = await Promise.all([
      loadPeople(),
      getBackendSrv().get<Holders>(`${at(role.uid)}/assignments`),
    ]);
    setPicked(holders);
    return people;
  }, [role.uid]);

  const fields: Array<[keyof Holders, string]> = [
    ['users', t('zenith.roles.users', 'Users')],
    ['service_accounts', t('zenith.roles.service-accounts', 'Service accounts')],
    ['teams', t('zenith.roles.teams', 'Teams')],
  ];

  const save = async () => {
    setBusy(true);
    try {
      await getBackendSrv().put(`${at(role.uid)}/assignments`, picked);
      onDismiss();
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal isOpen title={t('zenith.roles.holders', 'Who holds this role')} onDismiss={onDismiss}>
      {found.error && <Alert title={t('zenith.roles.failed', 'Could not load the roles')} />}
      {(!found.value || !picked) && !found.error && (
        <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />
      )}
      {found.value &&
        picked &&
        fields.map(([key, label]) => (
          <Field key={key} label={label} htmlFor={key}>
            <MultiCombobox
              id={key}
              options={found.value![key]}
              value={picked[key]}
              onChange={(chosen) => setPicked({ ...picked, [key]: chosen.map((one) => one.value) })}
            />
          </Field>
        ))}
      <Modal.ButtonRow>
        <Button variant="secondary" fill="outline" onClick={onDismiss}>
          {t('zenith.common.cancel', 'Cancel')}
        </Button>
        <Button disabled={busy || !picked} onClick={save}>
          {t('zenith.common.save', 'Save')}
        </Button>
      </Modal.ButtonRow>
    </Modal>
  );
}

type Basic = Role & { comesWith: string[] };

function BasicModal({ name, onDismiss }: { name: string; onDismiss: () => void }) {
  const uid = `basic_${name.toLowerCase()}`;
  const [kept, setKept] = useState<string[]>();
  const [busy, setBusy] = useState(false);
  const found = useAsync(async () => {
    const role = await getBackendSrv().get<Basic>(at(uid));
    setKept(role.permissions.map((one) => one.action));
    return role.comesWith;
  }, [uid]);

  const save = async () => {
    setBusy(true);
    try {
      await getBackendSrv().put(at(uid), { permissions: kept!.map((action) => ({ action })) });
      onDismiss();
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal isOpen title={name} onDismiss={onDismiss}>
      {found.error && <Alert title={t('zenith.roles.failed', 'Could not load the roles')} />}
      {!kept && !found.error && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
      {found.value && kept && (
        <Field label={t('zenith.roles.kept', 'Actions this role keeps')} htmlFor="kept">
          <MultiCombobox
            id="kept"
            options={found.value.map((action) => ({ value: action, label: action }))}
            value={kept}
            onChange={(chosen) => setKept(chosen.map((one) => one.value))}
          />
        </Field>
      )}
      <Modal.ButtonRow>
        <Button variant="secondary" fill="outline" onClick={onDismiss}>
          {t('zenith.common.cancel', 'Cancel')}
        </Button>
        <Button disabled={busy || !kept} onClick={save}>
          {t('zenith.common.save', 'Save')}
        </Button>
      </Modal.ButtonRow>
    </Modal>
  );
}

/** What Viewer, Editor and Admin may do here. Only the superadmin changes Admin or resets. */
function BasicRoles() {
  const [changing, setChanging] = useState<string>();
  const [resetting, setResetting] = useState(false);
  const root = config.bootData.user.isGrafanaAdmin;
  const names = root ? ['Viewer', 'Editor', 'Admin'] : ['Viewer', 'Editor'];

  return (
    <Stack direction="column" gap={1}>
      <Text element="h2" variant="h4">
        {t('zenith.roles.basic', 'Basic roles')}
      </Text>
      <Stack wrap="wrap">
        {names.map((name) => (
          <Button key={name} variant="secondary" onClick={() => setChanging(name)}>
            {t('zenith.roles.change', 'Change {{role}}', { role: name })}
          </Button>
        ))}
        {root && (
          <Button variant="destructive" fill="outline" onClick={() => setResetting(true)}>
            {t('zenith.roles.reset', 'Reset to defaults')}
          </Button>
        )}
      </Stack>
      {changing && <BasicModal name={changing} onDismiss={() => setChanging(undefined)} />}
      <ConfirmModal
        isOpen={resetting}
        title={t('zenith.roles.reset', 'Reset to defaults')}
        body={t('zenith.roles.reset-body', 'Every basic role of this organization gets back the actions it comes with.')}
        confirmText={t('zenith.roles.reset-confirm', 'Reset')}
        onConfirm={async () => {
          await getBackendSrv().post('/api/access-control/roles/hard-reset');
          setResetting(false);
        }}
        onDismiss={() => setResetting(false)}
      />
    </Stack>
  );
}

export default function RolesPage() {
  const found = useAsyncRetry(load, []);
  const [adding, setAdding] = useState(false);
  const [assigning, setAssigning] = useState<Role>();

  const save = async ({ permissions = '', ...values }: Values) => {
    // One permission to a line: the action, then what it is on.
    const rows = permissions
      .split('\n')
      .map((line) => line.trim().split(/\s+/))
      .filter(([action]) => action)
      .map(([action, scope = '']) => ({ action, scope }));
    await getBackendSrv().post('/api/access-control/roles', { ...values, permissions: rows });
    found.retry();
  };

  return (
    <Page
      navId="roles"
      subTitle={t('zenith.roles.about', 'A custom role adds rights to users, service accounts and teams.')}
    >
      <Page.Contents>
        {found.loading && !found.value && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.roles.failed', 'Could not load the roles')} />}
        {found.value && (
          <Section
            title={t('zenith.roles.custom', 'Custom roles')}
            add={t('zenith.roles.add', 'Add role')}
            empty={t('zenith.roles.none', 'No custom role yet')}
            rows={found.value}
            rowId={(row) => row.name}
            columns={[
              ['name', t('zenith.roles.name', 'Name'), (row) => row.displayName || row.name],
              ['description', t('zenith.roles.description', 'Description'), (row) => row.description],
              [
                'permissions',
                t('zenith.roles.permissions', 'Permissions'),
                (row) => row.permissions.map((p) => `${p.action} ${p.scope}`.trim()).join(', '),
              ],
            ]}
            onAdd={() => setAdding(true)}
            onDelete={async (row) => {
              // The confirmation covers taking it from whoever holds it.
              await getBackendSrv().delete(`${at(row.uid)}?force=true`);
              found.retry();
            }}
            actions={(row) => (
              <Button variant="secondary" size="sm" onClick={() => setAssigning(row)}>
                {t('zenith.roles.assign', 'Assign')}
              </Button>
            )}
          />
        )}
        <BasicRoles />
        {adding && (
          <FormModal
            title={t('zenith.roles.add', 'Add role')}
            inputs={[
              { key: 'name', label: t('zenith.roles.name', 'Name'), required: true },
              { key: 'displayName', label: t('zenith.roles.display-name', 'Name shown') },
              { key: 'description', label: t('zenith.roles.description', 'Description') },
              {
                key: 'permissions',
                label: t('zenith.roles.lines', 'Permissions, one to a line: action and scope'),
                kind: 'area',
              },
            ]}
            initial={{}}
            onSave={save}
            onDismiss={() => setAdding(false)}
          />
        )}
        {assigning && <AssignModal role={assigning} onDismiss={() => setAssigning(undefined)} />}
      </Page.Contents>
    </Page>
  );
}
