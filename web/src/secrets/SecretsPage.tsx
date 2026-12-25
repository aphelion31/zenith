// Purpose: Secure values and the keepers they may live in.
// Caller: the route /admin/secrets.
// Dependencies: upstream's page frame, /api/secure-values, /api/keepers.
// Side effects: adds, changes, tests and removes secrets and keepers.
import { useState } from 'react';
import { useAsyncRetry } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert, Button, LoadingPlaceholder, Stack } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

import { type FieldSpec, FormModal, Section, type Values } from '../common/Section';

interface SecureValue {
  name: string;
  description: string;
  version: number;
  keeper: string;
  reference: string;
}

interface Keeper {
  name: string;
  description: string;
  url: string;
  mount: string;
  kind: string;
  region: string;
}

const load = async () => {
  const [values, keepers] = await Promise.all([
    getBackendSrv().get<SecureValue[]>('/api/secure-values'),
    getBackendSrv().get<Keeper[]>('/api/keepers'),
  ]);
  return { values, keepers };
};

const at = (path: string, name: string) => `/api/${path}/${encodeURIComponent(name)}`;

type Editing = { what: 'value'; old?: SecureValue } | { what: 'vault' | 'aws' };

export default function SecretsPage() {
  const found = useAsyncRetry(load, []);
  const [editing, setEditing] = useState<Editing>();
  const keepers = found.value?.keepers ?? [];

  const named: FieldSpec[] = [
    { key: 'name', label: t('zenith.secrets.name', 'Name'), required: true },
    { key: 'description', label: t('zenith.secrets.description', 'Description') },
  ];

  const forms: Record<Editing['what'], { title: string; inputs: FieldSpec[] }> = {
    value: {
      title: t('zenith.secrets.value-title', 'Secure value'),
      inputs: [
        { ...named[0], fixed: editing?.what === 'value' && Boolean(editing.old) },
        named[1],
        { key: 'value', label: t('zenith.secrets.value', 'Value'), kind: 'password' },
        {
          key: 'keeper',
          label: t('zenith.secrets.keeper', 'Kept in'),
          options: [{ value: '', label: 'Zenith' }, ...keepers.map((k) => ({ value: k.name, label: k.name }))],
        },
        { key: 'reference', label: t('zenith.secrets.reference', 'Or where it already is in the keeper') },
      ],
    },
    vault: {
      title: t('zenith.secrets.add-vault', 'Add Vault keeper'),
      inputs: [
        ...named,
        { key: 'url', label: t('zenith.secrets.vault-url', 'Address of Vault'), required: true },
        { key: 'mount', label: t('zenith.secrets.mount', 'KV version 2 mount') },
        { key: 'token', label: t('zenith.secrets.token', 'Token'), kind: 'password', required: true },
      ],
    },
    aws: {
      title: t('zenith.secrets.add-aws', 'Add AWS Secrets Manager keeper'),
      inputs: [
        ...named,
        { key: 'region', label: t('zenith.secrets.region', 'Region'), required: true },
        { key: 'access_key', label: t('zenith.secrets.access-key', 'Access key ID'), required: true },
        {
          key: 'secret_key',
          label: t('zenith.secrets.secret-key', 'Secret access key'),
          kind: 'password',
          required: true,
        },
        { key: 'role_arn', label: t('zenith.secrets.role', 'Role to assume') },
        { key: 'external_id', label: t('zenith.secrets.external-id', 'External ID of the role') },
        { key: 'kms_key_id', label: t('zenith.secrets.kms', 'KMS key for new secrets') },
        { key: 'url', label: t('zenith.secrets.endpoint', 'Another endpoint') },
      ],
    },
  };

  const save = async (values: Values) => {
    if (editing?.what !== 'value') {
      await getBackendSrv().post('/api/keepers', { ...values, kind: editing?.what });
    } else if (editing.old) {
      await getBackendSrv().put(at('secure-values', editing.old.name), values);
    } else {
      await getBackendSrv().post('/api/secure-values', values);
    }
    found.retry();
  };

  const remove = async (path: string, name: string) => {
    await getBackendSrv().delete(at(path, name));
    found.retry();
  };

  return (
    <Page
      navId="secrets"
      subTitle={t('zenith.secrets.about', 'A value is written once and never shown. Use it as $secret:name.')}
    >
      <Page.Contents>
        {found.loading && !found.value && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.secrets.failed', 'Could not load the secrets')} />}
        {found.value && (
          <Stack direction="column" gap={4}>
            <Section
              title={t('zenith.secrets.values', 'Secure values')}
              add={t('zenith.secrets.add-value', 'Add secure value')}
              empty={t('zenith.secrets.no-values', 'No secure value yet')}
              rows={found.value.values}
              rowId={(row) => row.name}
              columns={[
                ['name', t('zenith.secrets.name', 'Name'), (row) => row.name],
                ['description', t('zenith.secrets.description', 'Description'), (row) => row.description],
                ['version', t('zenith.secrets.version', 'Version'), (row) => row.version],
                ['keeper', t('zenith.secrets.keeper', 'Kept in'), (row) => row.keeper || 'Zenith'],
              ]}
              onAdd={() => setEditing({ what: 'value' })}
              onDelete={(row) => remove('secure-values', row.name)}
              actions={(row) => (
                <Button
                  variant="secondary"
                  size="sm"
                  icon="pen"
                  aria-label={t('zenith.common.edit', 'Edit')}
                  onClick={() => setEditing({ what: 'value', old: row })}
                />
              )}
            />
            <Section
              title={t('zenith.secrets.keepers', 'Keepers')}
              add={t('zenith.secrets.add-vault', 'Add Vault keeper')}
              empty={t('zenith.secrets.no-keepers', 'Values are kept by Zenith')}
              rows={keepers}
              rowId={(row) => row.name}
              columns={[
                ['name', t('zenith.secrets.name', 'Name'), (row) => row.name],
                [
                  'kind',
                  t('zenith.secrets.kind', 'Type'),
                  (row) => (row.kind === 'aws' ? 'AWS Secrets Manager' : 'Vault'),
                ],
                ['where', t('zenith.secrets.where', 'Address'), (row) => row.region || row.url],
              ]}
              onAdd={() => setEditing({ what: 'vault' })}
              onDelete={(row) => remove('keepers', row.name)}
              actions={(row) => (
                <Button
                  variant="secondary"
                  size="sm"
                  onClick={() => getBackendSrv().post(`${at('keepers', row.name)}/test`, {}, { showSuccessAlert: true })}
                >
                  {t('zenith.secrets.test', 'Test')}
                </Button>
              )}
            />
            <div>
              <Button variant="secondary" icon="plus" onClick={() => setEditing({ what: 'aws' })}>
                {t('zenith.secrets.add-aws', 'Add AWS Secrets Manager keeper')}
              </Button>
            </div>
          </Stack>
        )}
        {editing && (
          <FormModal
            {...forms[editing.what]}
            initial={
              editing.what === 'value' && editing.old
                ? {
                    name: editing.old.name,
                    description: editing.old.description,
                    keeper: editing.old.keeper,
                    reference: editing.old.reference,
                  }
                : {}
            }
            onSave={save}
            onDismiss={() => setEditing(undefined)}
          />
        )}
      </Page.Contents>
    </Page>
  );
}
