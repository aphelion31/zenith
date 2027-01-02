// Purpose: Issues and replays over /api/issues.
// Caller: the issues pages.
// Dependencies: getBackendSrv.
// Side effects: change and saveSource write.
import { getBackendSrv } from '@grafana/runtime';

export type Status = 'open' | 'resolved' | 'ignored';

export interface Issue {
  id: number;
  app: string;
  title: string;
  status: Status;
  regression: boolean;
  assigneeId: number | null;
  assignee: string | null;
  firstSeen: string;
  lastSeen: string;
  count: number;
}

export interface Occurrence {
  /** When the server got it. */
  seenAt: string;
  /** By the browser's clock, as the replay is. */
  happenedAt: string;
  sessionId: string;
  pageUrl: string;
  browser: string;
  environment: string;
  release: string;
  stacktrace: string;
}

export interface IssueDetail extends Issue {
  occurrences: Occurrence[];
  /** Empty for who may not assign. */
  members: Array<{ id: number; name: string }>;
  datasourceUid?: string;
  selector?: string;
}

export interface Filter {
  status: Status | '';
  app: string;
  q: string;
  assignee?: number;
  page: number;
}

export interface Source {
  datasourceUid: string;
  selector: string;
  readUntil: string | null;
  lastError: string | null;
}

export interface Replay {
  /** Each event is the JSON the recorder sent. */
  recordings: Array<{ id: string; events: string[] }>;
  corrupt: number;
  missing: number;
  truncated: boolean;
}

export const listIssues = (filter: Filter) =>
  getBackendSrv().get<{ issues: Issue[]; more: boolean; apps: string[]; configured: boolean }>('/api/issues', filter);
export const readIssue = (id: string) => getBackendSrv().get<IssueDetail>(`/api/issues/${encodeURIComponent(id)}`);
export const changeIssue = (id: number, change: { status?: Status; assigneeId?: number | null }) =>
  getBackendSrv().patch(`/api/issues/${id}`, change);
export const readSource = () => getBackendSrv().get<Source>('/api/issues/settings');
export const saveSource = (datasourceUid: string, selector: string) =>
  getBackendSrv().put('/api/issues/settings', { datasourceUid, selector });
export const readReplay = (session: string, at: number) =>
  getBackendSrv().get<Replay>('/api/issues/replay', { session, at });
