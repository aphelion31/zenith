// Purpose: Who may open the public links that are shared by mail, and taking that away.
// Caller: the route /dashboard/public/users.
// Dependencies: upstream's page frame, @grafana/ui, /api/dashboards/public-dashboards.
// Side effects: changes who is invited to a link.
import { useState } from 'react';
import { useAsyncRetry } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv } from '@grafana/runtime';
import {
  Alert,
  Button,
  type Column,
  ConfirmModal,
  EmptyState,
  InteractiveTable,
  LoadingPlaceholder,
  TextLink,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';
import PageActionBar from 'app/core/components/PageActionBar/PageActionBar';

interface Link {
  uid: string;
  dashboardUid: string;
  title: string;
  slug: string;
  share: string;
  /** Addresses, one to a line. */
  recipients: string;
}

interface Invited {
  email: string;
  links: Link[];
}

const listPeople = async (): Promise<Invited[]> => {
  const found = await getBackendSrv().get<{ publicDashboards: Link[] }>('/api/dashboards/public-dashboards');
  const people = new Map<string, Link[]>();
  for (const link of found.publicDashboards) {
    for (const email of link.share === 'email' ? link.recipients.split('\n').filter(Boolean) : []) {
      people.set(email, [...(people.get(email) ?? []), link]);
    }
  }
  return [...people].map(([email, links]) => ({ email, links })).sort((a, b) => a.email.localeCompare(b.email));
};

const takeAway = async ({ email, links }: Invited) => {
  for (const link of links) {
    const recipients = link.recipients.split('\n').filter((one) => one && one !== email);
    await getBackendSrv().patch(
      `/api/dashboards/uid/${encodeURIComponent(link.dashboardUid)}/public-dashboards/${encodeURIComponent(link.uid)}`,
      { recipients }
    );
  }
};

export default function PeoplePage() {
  const people = useAsyncRetry(listPeople, []);
  const [search, setSearch] = useState('');
  const [doomed, setDoomed] = useState<Invited>();
  const found = (people.value ?? []).filter((one) => one.email.toLowerCase().includes(search.toLowerCase()));

  const columns: Array<Column<Invited>> = [
    {
      id: 'email',
      header: t('zenith.public.email', 'Email'),
      cell: ({ row: { original } }) => original.email,
    },
    {
      id: 'dashboards',
      header: t('zenith.public.dashboards', 'Dashboards'),
      cell: ({ row: { original } }) =>
        original.links.map((link) => (
          <div key={link.uid}>
            <TextLink href={`/d/${link.dashboardUid}/${link.slug}`}>{link.title}</TextLink>
          </div>
        )),
    },
    {
      id: 'actions',
      header: '',
      disableGrow: true,
      cell: ({ row: { original } }) => (
        <Button variant="destructive" size="sm" onClick={() => setDoomed(original)}>
          {t('zenith.public.revoke', 'Revoke access')}
        </Button>
      ),
    },
  ];

  return (
    <Page navId="dashboards/public" pageNav={{ text: t('zenith.public.title', 'People with access') }}>
      <Page.Contents>
        {people.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {people.error && <Alert title={t('zenith.public.failed', 'Could not load the people')} />}
        {people.value &&
          (people.value.length === 0 ? (
            <EmptyState variant="call-to-action" message={t('zenith.public.none', 'No one is invited by email')} />
          ) : (
            <>
              <PageActionBar searchQuery={search} setSearchQuery={setSearch} />
              <InteractiveTable columns={columns} data={found} getRowId={(one) => one.email} />
            </>
          ))}
        <ConfirmModal
          isOpen={Boolean(doomed)}
          title={t('zenith.public.revoke', 'Revoke access')}
          body={t('zenith.public.revoke-body', 'Remove {{email}} from every public link?', { email: doomed?.email })}
          confirmText={t('zenith.public.revoke', 'Revoke access')}
          onDismiss={() => setDoomed(undefined)}
          onConfirm={async () => {
            if (doomed) {
              await takeAway(doomed);
              setDoomed(undefined);
              people.retry();
            }
          }}
        />
      </Page.Contents>
    </Page>
  );
}
