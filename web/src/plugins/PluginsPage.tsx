// Purpose: The plugins installed from a ZIP: adding, turning an app on for this org, removing.
// Caller: the route /plugins, patched into upstream's in place of its catalogue.
// Dependencies: upstream's page frame, /api/plugins.
// Side effects: installs and removes plugins, changes their settings. Reloads the page after each,
// as the frontend reads its plugins when it starts.
import { useState } from 'react';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { config, getBackendSrv } from '@grafana/runtime';
import { Alert, Button, ConfirmModal, Field, FileUpload, LoadingPlaceholder, Stack, Text } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

interface Plugin {
  id: string;
  name: string;
  type: string;
  signature: string;
  enabled: boolean;
  info: { version: string };
}

const load = async () => {
  const all = await getBackendSrv().get<Plugin[]>('/api/plugins');
  return all.filter((plugin) => plugin.signature !== 'internal');
};

const reload = () => window.location.reload();
const at = (id: string, what: string) => `/api/plugins/${encodeURIComponent(id)}/${what}`;

export default function PluginsPage() {
  const found = useAsync(load, []);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState<string>();
  const [removing, setRemoving] = useState<Plugin>();

  // The ZIP goes as it is, which the frontend's own request helper does not do.
  const upload = async (file: File) => {
    setBusy(true);
    setRefused(undefined);
    const answer = await fetch(`${config.appSubUrl}/api/plugins/upload`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/zip' },
      body: file,
    });
    if (answer.ok) {
      return reload();
    }
    const body = await answer.json().catch(() => ({}));
    setRefused(body.message ?? answer.statusText);
    setBusy(false);
  };

  return (
    <Page navId="plugins">
      <Page.Contents>
        <Stack direction="column" gap={2}>
          <Field
            label={t('zenith.plugins.upload', 'Install or update from a ZIP')}
            description={t(
              'zenith.plugins.upload-hint',
              'Panels, apps and data sources that run in the browser. Nothing is downloaded from the internet.'
            )}
          >
            <FileUpload
              accept=".zip"
              onFileUpload={(event) => {
                const file = event.currentTarget.files?.[0];
                if (file && !busy) {
                  void upload(file);
                }
              }}
            >
              {t('zenith.plugins.choose', 'Choose a ZIP')}
            </FileUpload>
          </Field>
          {refused && <Alert title={refused} />}
          {found.loading && <LoadingPlaceholder text={t('zenith.plugins.loading', 'Loading…')} />}
          {found.value?.length === 0 && <Text>{t('zenith.plugins.none', 'No plugin is installed.')}</Text>}
          {found.value?.map((plugin) => (
            <Stack key={plugin.id} alignItems="center" justifyContent="space-between" wrap="wrap">
              <Text>{`${plugin.name} (${plugin.id}) ${plugin.info.version}, ${plugin.type}, ${plugin.signature}`}</Text>
              <Stack>
                {plugin.type === 'app' && (
                  <Button
                    variant="secondary"
                    onClick={() =>
                      getBackendSrv()
                        .post(at(plugin.id, 'settings'), { enabled: !plugin.enabled, pinned: !plugin.enabled })
                        .then(reload)
                    }
                  >
                    {plugin.enabled
                      ? t('zenith.plugins.disable', 'Disable')
                      : t('zenith.plugins.enable', 'Enable')}
                  </Button>
                )}
                <Button variant="destructive" onClick={() => setRemoving(plugin)}>
                  {t('zenith.plugins.remove', 'Remove')}
                </Button>
              </Stack>
            </Stack>
          ))}
        </Stack>
        {removing && (
          <ConfirmModal
            isOpen
            title={t('zenith.plugins.remove-title', 'Remove plugin')}
            body={removing.name}
            confirmText={t('zenith.plugins.remove', 'Remove')}
            onConfirm={() => getBackendSrv().post(at(removing.id, 'uninstall')).then(reload)}
            onDismiss={() => setRemoving(undefined)}
          />
        )}
      </Page.Contents>
    </Page>
  );
}
