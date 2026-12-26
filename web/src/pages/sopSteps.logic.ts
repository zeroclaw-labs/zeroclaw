import type { SopStep } from '@/lib/sops';

export function blankStep(steps: readonly SopStep[]): SopStep {
  // Draft steps keep their numbers through deletes and moves until the gateway renumbers them on save.
  const highest = steps.reduce((max, step) => Math.max(max, step.number), 0);
  return {
    number: highest + 1,
    title: '',
    body: '',
    kind: 'execute',
    requires_confirmation: false,
    suggested_tools: [],
  };
}
