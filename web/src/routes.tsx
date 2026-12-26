// Purpose: The pages Zenith has and Grafana does not, as routes beside upstream's own.
// Caller: upstream's public/app/routes/routes.tsx, patched.
// Dependencies: upstream's SafeDynamicImport.
// Side effects: none.
import { SafeDynamicImport } from 'app/core/components/DynamicImports/SafeDynamicImport';
import { type RouteDescriptor } from 'app/core/navigation/types';

import { registerDashboardInsights } from './usage/register';

/** The server refuses anyone else, this only keeps the page from being opened for nothing. */
const orgAdmin = () => ['Admin', 'ServerAdmin'];

export function getZenithRoutes(): RouteDescriptor[] {
  registerDashboardInsights();
  const reportEditor = SafeDynamicImport(
    () => import(/* webpackChunkName: "ZenithReportEdit" */ './reports/ReportEditPage')
  );
  return [
    {
      // Declared before upstream's catalogue, so it takes its place.
      path: '/plugins',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithPlugins" */ './plugins/PluginsPage')),
    },
    {
      path: '/reports',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithReports" */ './reports/ReportsPage')),
    },
    { path: '/reports/new', roles: orgAdmin, component: reportEditor },
    { path: '/reports/edit/:id', roles: orgAdmin, component: reportEditor },
    {
      path: '/reports/settings',
      roles: orgAdmin,
      component: SafeDynamicImport(
        () => import(/* webpackChunkName: "ZenithReportSettings" */ './reports/ReportSettingsPage')
      ),
    },
    {
      path: '/admin/roles',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithRoles" */ './roles/RolesPage')),
    },
    {
      path: '/admin/secrets',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithSecrets" */ './secrets/SecretsPage')),
    },
    {
      path: '/admin/custom',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithCustom" */ './custom/CustomPage')),
    },
    {
      path: '/admin/banner',
      roles: orgAdmin,
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithBanner" */ './banner/BannerPage')),
    },
    {
      path: '/dashboard/public/users',
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithPublicPeople" */ './public/PeoplePage')),
    },
    {
      // Ranked above `/connections/*`, so it takes the place of upstream's page that only advertises.
      path: '/connections/datasources/edit/:uid/permissions',
      component: SafeDynamicImport(() => import(/* webpackChunkName: "ZenithLabelRules" */ './lbac/LabelRulesPage')),
    },
  ];
}
