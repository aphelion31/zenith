// Purpose: How much a data source was queried, below its settings.
// Caller: upstream's EditDataSource, patched.
// Dependencies: @grafana/ui, /api/datasources/uid/{uid}/usage.
// Side effects: none, it only reads.
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert } from '@grafana/ui';

interface Usage {
  queries: number;
  errors: number;
  queriesToday: number;
  errorsToday: number;
}

export function ZenithSourceUsage({ uid }: { uid: string }) {
  // Refused to people who may not edit, who then see nothing of it.
  const { value } = useAsync(
    () =>
      getBackendSrv().get<Usage>(`/api/datasources/uid/${encodeURIComponent(uid)}/usage`, undefined, undefined, {
        showErrorAlert: false,
      }),
    [uid]
  );

  if (!value) {
    return null;
  }
  return (
    <Alert severity="info" title={t('zenith.insights.title', 'Usage insights')}>
      {t(
        'zenith.insights.source',
        '{{queries}} queries with {{errors}} errors in the last 30 days, {{queriesToday}} queries with {{errorsToday}} errors today.',
        { ...value }
      )}
    </Alert>
  );
}
