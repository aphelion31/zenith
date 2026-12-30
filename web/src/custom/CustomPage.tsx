// Purpose: The APIs an org declares for itself, their kinds and their objects.
// Caller: the route /admin/custom.
// Dependencies: upstream's page frame, /api/custom/apis.
// Side effects: declares and removes APIs, kinds and objects.
import { useState } from 'react';
import { useAsyncRetry } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert, Button, LoadingPlaceholder, Stack } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

import { type FieldSpec, FormModal, Section, type Values } from '../common/Section';

interface Api {
  name: string;
  title: string;
  description: string;
}

interface Kind {
  kind: string;
  resource: string;
  schema: object;
}

interface Item {
  name: string;
  version: number;
  spec: object;
}

const get = <T,>(path: string) => getBackendSrv().get<T>(path);
const apiPath = (...parts: string[]) => ['/api/custom/apis', ...parts.map(encodeURIComponent)].join('/');
const pretty = (value: object) => JSON.stringify(value, null, 2);

type Editing = { what: 'api'; old?: Api } | { what: 'kind'; old?: Kind } | { what: 'object'; old?: Item };

export default function CustomPage() {
  const [api, setApi] = useState<string>();
  const [resource, setResource] = useState<string>();
  const [editing, setEditing] = useState<Editing>();
  const apis = useAsyncRetry(() => get<Api[]>(apiPath()), []);
  const kinds = useAsyncRetry(async () => (api ? get<Kind[]>(apiPath(api, 'kinds')) : []), [api]);
  const items = useAsyncRetry(
    async () => (api && resource ? get<Item[]>(apiPath(api, resource)) : []),
    [api, resource]
  );

  const name: FieldSpec = { key: 'name', label: t('zenith.custom.name', 'Name'), required: true };
  const fixed = Boolean(editing?.old);
  const forms: Record<Editing['what'], { title: string; inputs: FieldSpec[] }> = {
    api: {
      title: t('zenith.custom.api', 'API'),
      inputs: [
        { ...name, fixed },
        { key: 'title', label: t('zenith.custom.title', 'Title'), required: true },
        { key: 'description', label: t('zenith.custom.description', 'Description') },
      ],
    },
    kind: {
      title: t('zenith.custom.kind', 'Kind'),
      inputs: [
        { key: 'kind', label: t('zenith.custom.kind', 'Kind'), required: true },
        { key: 'resource', label: t('zenith.custom.resource', 'Resource'), required: true, fixed },
        { key: 'schema', label: t('zenith.custom.schema', 'Schema of spec, as JSON'), kind: 'area', required: true },
      ],
    },
    object: {
      title: t('zenith.custom.object', 'Object'),
      inputs: [
        { ...name, fixed },
        { key: 'spec', label: t('zenith.custom.spec', 'Spec, as JSON'), kind: 'area', required: true },
      ],
    },
  };

  const initial = (): Values => {
    if (editing?.what === 'api' && editing.old) {
      return { ...editing.old };
    }
    if (editing?.what === 'kind') {
      return editing.old ? { ...editing.old, schema: pretty(editing.old.schema) } : { schema: '{"type": "object"}' };
    }
    if (editing?.what === 'object') {
      return editing.old ? { name: editing.old.name, spec: pretty(editing.old.spec) } : { spec: '{}' };
    }
    return {};
  };

  /** JSON that does not parse is told like any other refusal. */
  const parsed = (text: string): unknown => {
    try {
      return JSON.parse(text);
    } catch (error) {
      window.alert(t('zenith.custom.bad-json', 'That is not JSON'));
      throw error;
    }
  };

  const save = async (values: Values) => {
    const srv = getBackendSrv();
    if (editing?.what === 'api') {
      await (editing.old ? srv.put(apiPath(editing.old.name), values) : srv.post(apiPath(), values));
      apis.retry();
    } else if (editing?.what === 'kind' && api) {
      const body = { ...values, schema: parsed(values.schema) };
      await (editing.old
        ? srv.put(apiPath(api, 'kinds', editing.old.resource), body)
        : srv.post(apiPath(api, 'kinds'), body));
      kinds.retry();
    } else if (editing?.what === 'object' && api && resource) {
      const spec = parsed(values.spec);
      await (editing.old
        ? srv.put(apiPath(api, resource, editing.old.name), { spec, version: editing.old.version })
        : srv.post(apiPath(api, resource), { name: values.name, spec }));
      items.retry();
    }
  };

  const edit = (next: Editing) => (
    <Button
      variant="secondary"
      size="sm"
      icon="pen"
      aria-label={t('zenith.common.edit', 'Edit')}
      onClick={() => setEditing(next)}
    />
  );
  const open = (onClick: () => void) => (
    <Button variant="secondary" size="sm" onClick={onClick}>
      {t('zenith.custom.open', 'Open')}
    </Button>
  );

  return (
    <Page navId="custom-kinds">
      <Page.Contents>
        {apis.loading && !apis.value && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {apis.error && <Alert title={t('zenith.custom.failed', 'Could not load the APIs')} />}
        {apis.value && (
          <Stack direction="column" gap={4}>
            <Section
              title={t('zenith.custom.apis', 'APIs')}
              add={t('zenith.custom.add-api', 'Add API')}
              empty={t('zenith.custom.no-apis', 'No API is declared yet')}
              rows={apis.value}
              rowId={(row) => row.name}
              columns={[
                ['name', t('zenith.custom.name', 'Name'), (row) => row.name],
                ['title', t('zenith.custom.title', 'Title'), (row) => row.title],
                ['description', t('zenith.custom.description', 'Description'), (row) => row.description],
              ]}
              onAdd={() => setEditing({ what: 'api' })}
              onDelete={async (row) => {
                await getBackendSrv().delete(apiPath(row.name));
                setApi(undefined);
                setResource(undefined);
                apis.retry();
              }}
              actions={(row) => (
                <>
                  {open(() => {
                    setApi(row.name);
                    setResource(undefined);
                  })}
                  {edit({ what: 'api', old: row })}
                </>
              )}
            />
            {api && (
              <Section
                title={t('zenith.custom.kinds-of', 'Kinds of {{api}}', { api })}
                add={t('zenith.custom.add-kind', 'Add kind')}
                empty={t('zenith.custom.no-kinds', 'No kind is declared yet')}
                rows={kinds.value ?? []}
                rowId={(row) => row.resource}
                columns={[
                  ['kind', t('zenith.custom.kind', 'Kind'), (row) => row.kind],
                  ['resource', t('zenith.custom.resource', 'Resource'), (row) => row.resource],
                ]}
                onAdd={() => setEditing({ what: 'kind' })}
                onDelete={async (row) => {
                  await getBackendSrv().delete(apiPath(api, 'kinds', row.resource));
                  setResource(undefined);
                  kinds.retry();
                }}
                actions={(row) => (
                  <>
                    {open(() => setResource(row.resource))}
                    {edit({ what: 'kind', old: row })}
                  </>
                )}
              />
            )}
            {api && resource && (
              <Section
                title={t('zenith.custom.objects-of', 'Objects of {{resource}}', { resource })}
                add={t('zenith.custom.add-object', 'Add object')}
                empty={t('zenith.custom.no-objects', 'No object yet')}
                rows={items.value ?? []}
                rowId={(row) => row.name}
                columns={[
                  ['name', t('zenith.custom.name', 'Name'), (row) => row.name],
                  ['version', t('zenith.custom.version', 'Version'), (row) => row.version],
                ]}
                onAdd={() => setEditing({ what: 'object' })}
                onDelete={async (row) => {
                  await getBackendSrv().delete(apiPath(api, resource, row.name));
                  items.retry();
                }}
                actions={(row) => edit({ what: 'object', old: row })}
              />
            )}
          </Stack>
        )}
        {editing && (
          <FormModal
            {...forms[editing.what]}
            initial={initial()}
            onSave={save}
            onDismiss={() => setEditing(undefined)}
          />
        )}
      </Page.Contents>
    </Page>
  );
}
