// Purpose: The reports of an org as the server keeps them, over /api/reports.
// Caller: the report pages.
// Dependencies: getBackendSrv.
// Side effects: create, change, remove and send reports.
import { getBackendSrv } from '@grafana/runtime';

export interface ReportItem {
  dashboard: { uid: string; name: string };
  timeRange?: { from: string; to: string } | null;
  reportVariables?: Record<string, string | string[]> | null;
  tables?: number[];
}

export interface Schedule {
  frequency: string;
  startDate: string;
  endDate: string;
  timeZone: string;
  workdaysOnly: boolean;
  dayOfMonth: string;
  intervalAmount: number;
  intervalFrequency: string;
}

export interface ReportOptions {
  layout?: string;
  orientation?: string;
  csvEncoding?: string;
  pdfCombineOneFile?: boolean;
  pdfShowTemplateVariables?: boolean;
  timeRange?: { from: string; to: string };
}

export interface ReportSpec {
  name: string;
  recipients: string;
  replyTo: string;
  subject: string;
  message: string;
  formats: string[];
  dashboards: ReportItem[];
  schedule: Schedule;
  options: ReportOptions;
  state: string;
  enableDashboardUrl: boolean;
  enableCsv: boolean;
  scaleFactor: number;
  urls: Array<{ title: string; url: string }>;
}

export interface Report extends ReportSpec {
  id: number;
  updated: string;
}

export const emptyReport = (): ReportSpec => ({
  name: '',
  recipients: '',
  replyTo: '',
  subject: '',
  message: '',
  formats: ['pdf'],
  dashboards: [],
  schedule: {
    frequency: 'weekly',
    startDate: '',
    endDate: '',
    timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    workdaysOnly: false,
    dayOfMonth: '',
    intervalAmount: 1,
    intervalFrequency: 'days',
  },
  options: { layout: 'grid', orientation: 'landscape', timeRange: { from: 'now-7d', to: 'now' } },
  state: '',
  enableDashboardUrl: true,
  enableCsv: false,
  scaleFactor: 1,
  urls: [],
});

export const listReports = () => getBackendSrv().get<Report[]>('/api/reports');
export const readReport = (id: string) => getBackendSrv().get<Report>(`/api/reports/${encodeURIComponent(id)}`);
export const saveReport = (id: string | undefined, spec: ReportSpec) =>
  id
    ? getBackendSrv().put(`/api/reports/${encodeURIComponent(id)}`, spec)
    : getBackendSrv().post('/api/reports', spec);
export const removeReport = (id: number) => getBackendSrv().delete(`/api/reports/${id}`);
export const sendTest = (spec: ReportSpec) => getBackendSrv().post('/api/reports/test-email', spec);
export const sendNow = (id: number) =>
  getBackendSrv().post('/api/reports/email', { id, useEmailsFromReport: true });
