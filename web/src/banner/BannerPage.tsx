// Purpose: Where an admin writes the banner of the org.
// Caller: the route /admin/banner.
// Dependencies: upstream's page frame, @grafana/ui, the banner API.
// Side effects: saves the banner.
import { useState } from 'react';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { Alert, Button, Field, LoadingPlaceholder, Switch, TextArea } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

import { type Banner, readBanner, saveBanner } from './api';

function BannerForm({ initial }: { initial: Banner }) {
  const [message, setMessage] = useState(initial.message);
  const [dismissible, setDismissible] = useState(initial.dismissible);
  const [busy, setBusy] = useState(false);

  return (
    <form
      onSubmit={async (event) => {
        event.preventDefault();
        setBusy(true);
        try {
          await saveBanner(message, dismissible);
        } finally {
          setBusy(false);
        }
      }}
    >
      <Field
        label={t('zenith.banner.message', 'Message')}
        description={t('zenith.banner.message-help', 'Markdown. An empty message shows no banner.')}
      >
        <TextArea rows={5} maxLength={2000} value={message} onChange={(e) => setMessage(e.currentTarget.value)} />
      </Field>
      <Field label={t('zenith.banner.dismissible', 'People may close it')}>
        <Switch value={dismissible} onChange={(e) => setDismissible(e.currentTarget.checked)} />
      </Field>
      <Button type="submit" disabled={busy}>
        {t('zenith.common.save', 'Save')}
      </Button>
    </form>
  );
}

export default function BannerPage() {
  const found = useAsync(readBanner, []);

  return (
    <Page navId="banner-settings">
      <Page.Contents>
        {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.banner.failed', 'Could not load the banner')} />}
        {found.value && <BannerForm initial={found.value} />}
      </Page.Contents>
    </Page>
  );
}
