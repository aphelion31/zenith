// Purpose: The banner of the org over /api/org/banner.
// Caller: the banner above each page and its settings page.
// Dependencies: getBackendSrv.
// Side effects: save and close write.
import { getBackendSrv } from '@grafana/runtime';

export interface Banner {
  message: string;
  dismissible: boolean;
  /** The message as safe HTML, null when this account is not to see it. */
  html: string | null;
}

/** Said on the window after a save, so the banner on screen is read again. */
export const BANNER_SAVED = 'zenith-banner-saved';

export const readBanner = () => getBackendSrv().get<Banner>('/api/org/banner', undefined, undefined, { showErrorAlert: false });
export const saveBanner = async (message: string, dismissible: boolean) => {
  await getBackendSrv().put('/api/org/banner', { message, dismissible });
  window.dispatchEvent(new Event(BANNER_SAVED));
};
export const closeBanner = () => getBackendSrv().post('/api/org/banner/dismiss');
