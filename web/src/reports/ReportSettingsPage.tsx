// Purpose: What every report of the org looks like: PDF, mail pictures, footer and logos.
// Caller: the route /reports/settings.
// Dependencies: upstream's page frame, @grafana/ui, /api/reports/settings.
// Side effects: saves the settings.
import { useState } from 'react';
import { useAsync } from 'react-use';

import { t } from '@grafana/i18n';
import { getBackendSrv, locationService } from '@grafana/runtime';
import {
  Alert,
  Button,
  Combobox,
  Field,
  FieldSet,
  FileUpload,
  Input,
  LinkButton,
  LoadingPlaceholder,
  Stack,
  Switch,
} from '@grafana/ui';
import { Page } from 'app/core/components/Page/Page';

interface FooterItem {
  type: string;
  value: string;
  color: string;
  fontSize: string;
  fontStyle: string;
  fontWeight: string;
}

interface Settings {
  pdfDashboardTitleEnabled: boolean;
  pdfTimeRangeEnabled: boolean;
  pdfHeaderEnabled: boolean;
  pdfTheme: string;
  embeddedImageTheme: string;
  footerFontFamily: string;
  footerItems: FooterItem[];
  branding: {
    reportLogoUrl: string;
    emailLogoUrl: string;
    emailFooterMode: string;
    emailFooterText: string;
    emailFooterLink: string;
  };
}

/** The server keeps an uploaded picture and answers with its address. */
const dataUrl = (file: File) =>
  new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });

function SettingsForm({ initial }: { initial: Settings }) {
  const [settings, setSettings] = useState(initial);
  const change = (part: Partial<Settings>) => setSettings((old) => ({ ...old, ...part }));
  const brand = settings.branding;
  const branding = (part: Partial<Settings['branding']>) => change({ branding: { ...brand, ...part } });
  const item = (at: number, part: Partial<FooterItem>) =>
    change({ footerItems: settings.footerItems.map((one, i) => (i === at ? { ...one, ...part } : one)) });
  const themes = [
    { value: 'light', label: t('zenith.reports.settings.light', 'Light') },
    { value: 'dark', label: t('zenith.reports.settings.dark', 'Dark') },
  ];
  const flags = [
    ['pdfDashboardTitleEnabled', t('zenith.reports.settings.title-shown', 'Dashboard title in the PDF')],
    ['pdfTimeRangeEnabled', t('zenith.reports.settings.range-shown', 'Time range in the PDF')],
    ['pdfHeaderEnabled', t('zenith.reports.settings.header-shown', 'Header in the PDF')],
  ] as const;
  const logo = (key: 'reportLogoUrl' | 'emailLogoUrl', label: string) => (
    <Field label={label}>
      <Stack alignItems="center">
        <Input value={brand[key]} placeholder="https://" onChange={(e) => branding({ [key]: e.currentTarget.value })} />
        <FileUpload
          accept="image/png,image/jpeg,image/svg+xml"
          onFileUpload={async (event) => {
            const file = event.currentTarget.files?.[0];
            if (file) {
              branding({ [key]: await dataUrl(file) });
            }
          }}
        />
      </Stack>
    </Field>
  );

  return (
    <form
      onSubmit={async (event) => {
        event.preventDefault();
        await getBackendSrv().post('/api/reports/settings', settings);
        locationService.push('/reports');
      }}
    >
      <FieldSet label="PDF">
        {flags.map(([key, label]) => (
          <Field key={key} label={label}>
            <Switch value={settings[key]} onChange={(e) => change({ [key]: e.currentTarget.checked })} />
          </Field>
        ))}
        <Field label={t('zenith.reports.settings.pdf-theme', 'PDF theme')}>
          <Combobox
            value={settings.pdfTheme || 'light'}
            options={themes}
            onChange={(picked) => change({ pdfTheme: picked.value })}
          />
        </Field>
        <Field label={t('zenith.reports.settings.image-theme', 'Theme of the pictures in mails')}>
          <Combobox
            value={settings.embeddedImageTheme || 'light'}
            options={themes}
            onChange={(picked) => change({ embeddedImageTheme: picked.value })}
          />
        </Field>
      </FieldSet>

      <FieldSet label={t('zenith.reports.settings.footer', 'PDF footer')}>
        <Field label={t('zenith.reports.settings.font', 'Font')}>
          <Combobox
            value={settings.footerFontFamily || 'helvetica'}
            options={['helvetica', 'times', 'courier'].map((value) => ({ value, label: value }))}
            onChange={(picked) => change({ footerFontFamily: picked.value })}
          />
        </Field>
        {settings.footerItems.map((one, at) => (
          <Stack key={at}>
            <Combobox
              width={18}
              value={one.type}
              options={[
                { value: 'text', label: t('zenith.reports.settings.text', 'Text') },
                { value: 'pageNumber', label: t('zenith.reports.settings.page', 'Page number') },
                { value: 'date', label: t('zenith.reports.settings.date', 'Date') },
              ]}
              onChange={(picked) => item(at, { type: picked.value })}
            />
            <Input
              aria-label={t('zenith.reports.settings.value', 'Value')}
              value={one.value}
              maxLength={200}
              onChange={(e) => item(at, { value: e.currentTarget.value })}
            />
            <Button
              type="button"
              variant="secondary"
              icon="trash-alt"
              aria-label={t('zenith.reports.settings.remove', 'Remove footer item')}
              onClick={() => change({ footerItems: settings.footerItems.filter((_, i) => i !== at) })}
            />
          </Stack>
        ))}
        <Button
          type="button"
          variant="secondary"
          icon="plus"
          disabled={settings.footerItems.length >= 6}
          onClick={() =>
            change({
              footerItems: [
                ...settings.footerItems,
                { type: 'text', value: '', color: '', fontSize: '', fontStyle: '', fontWeight: '' },
              ],
            })
          }
        >
          {t('zenith.reports.settings.add', 'Add footer item')}
        </Button>
      </FieldSet>

      <FieldSet label={t('zenith.reports.settings.branding', 'Branding')}>
        {logo('reportLogoUrl', t('zenith.reports.settings.pdf-logo', 'Logo in the PDF'))}
        {logo('emailLogoUrl', t('zenith.reports.settings.mail-logo', 'Logo in mails'))}
        <Field label={t('zenith.reports.settings.mail-footer', 'Mail footer')}>
          <Combobox
            value={brand.emailFooterMode || 'default'}
            options={[
              { value: 'default', label: t('zenith.reports.settings.default', 'Default') },
              { value: 'sent-by', label: t('zenith.reports.settings.sent-by', 'Sent by') },
              { value: 'none', label: t('zenith.reports.settings.none', 'None') },
            ]}
            onChange={(picked) => branding({ emailFooterMode: picked.value })}
          />
        </Field>
        {brand.emailFooterMode === 'sent-by' && (
          <>
            <Field label={t('zenith.reports.settings.footer-text', 'Footer text')}>
              <Input value={brand.emailFooterText} onChange={(e) => branding({ emailFooterText: e.currentTarget.value })} />
            </Field>
            <Field label={t('zenith.reports.settings.footer-link', 'Footer link')}>
              <Input value={brand.emailFooterLink} onChange={(e) => branding({ emailFooterLink: e.currentTarget.value })} />
            </Field>
          </>
        )}
      </FieldSet>

      <Stack>
        <Button type="submit">{t('zenith.common.save', 'Save')}</Button>
        <LinkButton href="/reports" variant="secondary" fill="outline">
          {t('zenith.common.cancel', 'Cancel')}
        </LinkButton>
      </Stack>
    </form>
  );
}

export default function ReportSettingsPage() {
  const found = useAsync(() => getBackendSrv().get<Settings>('/api/reports/settings'), []);

  return (
    <Page navId="reports" pageNav={{ text: t('zenith.reports.settings.heading', 'Report settings') }}>
      <Page.Contents>
        {found.loading && <LoadingPlaceholder text={t('zenith.common.loading', 'Loading...')} />}
        {found.error && <Alert title={t('zenith.reports.settings.failed', 'Could not load the report settings')} />}
        {found.value && <SettingsForm initial={found.value} />}
      </Page.Contents>
    </Page>
  );
}
