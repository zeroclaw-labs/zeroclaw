import { useLayoutEffect, useMemo } from 'react';
import type { ValidationWarning } from '@/lib/api';
import type { ConfigWarningTarget } from '@/lib/configWarningEvents';

/** Route a delayed warning inline only for the editing scope that submitted it. */
export function useConfigWarningTarget(
  show: (warnings: ValidationWarning[]) => void,
  scope?: string,
): ConfigWarningTarget {
  const target = useMemo(() => ({ scope, show, mounted: false }), [scope, show]);
  // Invalidate at commit, before async replies can reach a replaced editor.
  useLayoutEffect(() => {
    target.mounted = true;
    return () => { target.mounted = false; };
  }, [target]);
  return () => target.mounted ? target.show : undefined;
}
