// Purpose: The status of an issue, said and coloured the same everywhere.
// Caller: the issues pages.
// Dependencies: @grafana/ui.
// Side effects: none.
import { t } from '@grafana/i18n';
import { Badge, Stack } from '@grafana/ui';

import { type Issue, type Status } from './api';

export const statusName = (status: Status) =>
  ({
    open: t('zenith.issues.status.open', 'Open'),
    resolved: t('zenith.issues.status.resolved', 'Resolved'),
    ignored: t('zenith.issues.status.ignored', 'Ignored'),
  })[status];

export function StatusBadges({ issue }: { issue: Issue }) {
  const colour = { open: 'orange', resolved: 'green', ignored: 'blue' } as const;
  return (
    <Stack gap={1} wrap="nowrap">
      <Badge color={colour[issue.status]} text={statusName(issue.status)} />
      {issue.regression && <Badge color="red" text={t('zenith.issues.status.regression', 'Regression')} />}
    </Stack>
  );
}
