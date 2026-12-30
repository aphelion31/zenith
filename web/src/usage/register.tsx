// Purpose: Adds the usage button to every saved dashboard.
// Caller: the Zenith routes, once as the app starts.
// Dependencies: upstream's registry of toolbar actions.
// Side effects: registers one action.
import { registerDynamicDashNavAction } from 'app/features/dashboard-scene/utils/registerDynamicDashNavAction';

import { DashboardInsightsButton } from './DashboardInsights';

let registered = false;

export function registerDashboardInsights() {
  if (registered) {
    return;
  }
  registered = true;
  registerDynamicDashNavAction('right', {
    show: ({ dashboard }) => Boolean(dashboard?.uid),
    component: ({ dashboard }) => (dashboard?.uid ? <DashboardInsightsButton uid={dashboard.uid} /> : null),
  });
}
