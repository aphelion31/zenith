// Purpose: The one router of the frontend, react-router 8, under the names upstream code imports:
// `react-router-dom` (5) and `react-router-dom-v5-compat` are aliased here by the bundler.
// Caller: every upstream file that imports either of them.
// Dependencies: react-router, and the `history` object of upstream's locationService.
// Side effects: none, the history object changes the address.
import type { History, LocationDescriptorObject } from 'history';
import { type ComponentProps, type ReactNode, useLayoutEffect, useMemo, useState } from 'react';
import { type Navigator, parsePath, Router as CoreRouter, type To } from 'react-router';

export * from 'react-router';

type Props = ComponentProps<typeof CoreRouter> | { history: History; children?: ReactNode };

/** `<Router history>` as version 5 had it, else the router of version 8. */
export function Router(props: Props) {
  return 'history' in props ? <HistoryRouter {...props} /> : <CoreRouter {...props} />;
}

/** Version 5 needed a second router around version 6 code. There is only one now. */
export function CompatRouter({ children }: { children?: ReactNode }) {
  return <>{children}</>;
}

function HistoryRouter({ history, children }: { history: History; children?: ReactNode }) {
  const [now, setNow] = useState({ action: history.action, location: history.location });
  useLayoutEffect(() => {
    // It may have moved between the first render and here.
    setNow({ action: history.action, location: history.location });
    return history.listen((location, action) => setNow({ action, location }));
  }, [history]);
  const navigator = useMemo<Navigator>(() => {
    const path = (to: To) => (typeof to === 'string' ? parsePath(to) : to);
    return {
      createHref: (to) => history.createHref(path(to) as LocationDescriptorObject),
      go: (delta) => history.go(delta),
      push: (to, state) => history.push({ ...path(to), state }),
      replace: (to, state) => history.replace({ ...path(to), state }),
    };
  }, [history]);
  return (
    <CoreRouter location={now.location} navigationType={now.action as ComponentProps<typeof CoreRouter>['navigationType']} navigator={navigator}>
      {children}
    </CoreRouter>
  );
}
