// Purpose: The label rules of a data source: which series each team may read. The tab stands where
// upstream only advertises data source permissions.
// Caller: the route /connections/datasources/edit/:uid/permissions.
// Dependencies: upstream's data source tab frame, /api/datasources/uid/:uid/lbac/teams.
// Side effects: replaces the rules of the source.
import { useEffect, useState } from 'react';
import { useParams } from 'react-router-dom-v5-compat';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import { Alert, Box, Button, Combobox, Field, LoadingPlaceholder, Stack, TextArea } from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import { useDataSourceTabNav } from 'app/features/connections/hooks/useDataSourceTabNav';
import { EditDataSourceActions } from 'app/features/datasources/components/EditDataSourceActions';
import { useInitDataSourceSettings } from 'app/features/datasources/state/hooks';

interface TeamRules {
  teamUid: string;
  rules: string[];
}

interface Team {
  uid: string;
  name: string;
}

export default function LabelRulesPage() {
  const { uid = '' } = useParams<{ uid: string }>();
  useInitDataSourceSettings(uid);
  const { navId, pageNav } = useDataSourceTabNav('permissions');
  const path = `/api/datasources/uid/${encodeURIComponent(uid)}/lbac/teams`;
  const found = useAsync(async () => {
    const [rules, teams] = await Promise.all([
      getBackendSrv().get<{ rules: TeamRules[] }>(path),
      getBackendSrv().get<{ teams: Team[] }>('/api/teams/search', { perpage: 1000 }),
    ]);
    return { rules: rules.rules, teams: teams.teams };
  }, [path]);
  // One text per team, a selector per line.
  const [texts, setTexts] = useState<Array<{ teamUid: string; text: string }>>([]);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    setTexts((found.value?.rules ?? []).map((one) => ({ teamUid: one.teamUid, text: one.rules.join('\n') })));
  }, [found.value]);
  const teams = found.value?.teams ?? [];
  const free = teams.filter((team) => !texts.some((one) => one.teamUid === team.uid));

  const save = async () => {
    setBusy(true);
    try {
      const rules = texts.map((one) => ({
        teamUid: one.teamUid,
        rules: one.text.split('\n').filter((line) => line.trim() !== ''),
      }));
      await getBackendSrv().put(path, { rules });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Page navId={navId} pageNav={pageNav} actions={<EditDataSourceActions uid={uid} />}>
      <Page.Contents>
        <h2>{t('zenith.lbac.title', 'Team label rules')}</h2>
        <p>
          {t(
            'zenith.lbac.about',
            'A team with rules reads only the series its selectors allow. A team without rules reads everything it may query.'
          )}
        </p>
        {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.lbac.failed', 'Could not load the label rules')} />}
        {found.value && (
          <Stack direction="column">
            {texts.map((one) => (
              <Stack key={one.teamUid} alignItems="center">
                <Box grow={1}>
                  <Field
                    label={teams.find((team) => team.uid === one.teamUid)?.name ?? one.teamUid}
                    description={t('zenith.lbac.one-per-line', 'One selector per line, such as {namespace="prod"}')}
                  >
                    <TextArea
                      rows={3}
                      value={one.text}
                      onChange={(event) => {
                        const text = event.currentTarget.value;
                        setTexts((old) => old.map((o) => (o.teamUid === one.teamUid ? { ...o, text } : o)));
                      }}
                    />
                  </Field>
                </Box>
                <Button
                  variant="secondary"
                  icon="trash-alt"
                  aria-label={t('zenith.lbac.remove', 'Remove the rules of this team')}
                  onClick={() => setTexts((old) => old.filter((o) => o.teamUid !== one.teamUid))}
                />
              </Stack>
            ))}
            <Field label={t('zenith.lbac.add', 'Add rules for a team')}>
              <Combobox
                width={40}
                value={null}
                options={free.map((team) => ({ value: team.uid, label: team.name }))}
                onChange={(picked) => setTexts((old) => [...old, { teamUid: picked.value, text: '' }])}
              />
            </Field>
            <div>
              <Button onClick={save} disabled={busy}>
                {t('zenith.common.save', 'Save')}
              </Button>
            </div>
          </Stack>
        )}
      </Page.Contents>
    </Page>
  );
}
