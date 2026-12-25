// Purpose: The banner of the org above each page.
// Caller: upstream's AppChrome, patched.
// Dependencies: @grafana/ui, the banner API.
// Side effects: closing it is remembered by the server.
import { useEffect } from 'react';
import { useAsyncRetry } from 'react-use';

import { Alert } from '@grafana/ui';

import { BANNER_SAVED, closeBanner, readBanner } from './api';

export function ZenithBanner() {
  const { value, retry } = useAsyncRetry(readBanner, []);
  useEffect(() => {
    window.addEventListener(BANNER_SAVED, retry);
    return () => window.removeEventListener(BANNER_SAVED, retry);
  }, [retry]);

  if (!value?.html) {
    return null;
  }
  return (
    <Alert
      title=""
      severity="info"
      bottomSpacing={0}
      onRemove={value.dismissible ? () => closeBanner().then(retry) : undefined}
    >
      {/* The server renders the markdown and lets no raw HTML through. */}
      <div dangerouslySetInnerHTML={{ __html: value.html }} />
    </Alert>
  );
}
