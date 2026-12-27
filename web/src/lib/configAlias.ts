export function suggestConfigAlias(aliases: readonly string[]): string {
  const used = new Set(aliases);
  let candidate = "default";
  for (let suffix = 2; used.has(candidate); suffix += 1) {
    candidate = `default_${suffix}`;
  }
  return candidate;
}
