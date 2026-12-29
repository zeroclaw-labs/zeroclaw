/** Returns whether a Rust type hint starts with `Option<`, ignoring whitespace. */
export function isOptionTypeHint(typeHint: string): boolean {
  return typeHint.replace(/\s+/g, "").startsWith("Option<");
}

/** Normalize decimal or exponent notation without rounding the significand. */
function exactIntegerText(raw: string): string | undefined {
  const match = /^([+-]?)(\d*)(?:\.(\d+))?(?:[eE]([+-]?\d+))?$/.exec(raw);
  if (!match) return undefined;
  const [, sign, whole = "", fraction = "", exponent = "0"] = match;
  if (whole.length === 0 && fraction.length === 0) return undefined;
  const digits = (whole + fraction).replace(/^0+/, "");
  if (digits.length === 0) return "0";

  const shift = Number(exponent) - fraction.length;
  const end = digits.length + shift;
  // TOML integers have at most 19 decimal digits. Never pad arbitrarily;
  // the server still validates the field's actual type and value range.
  if (!Number.isSafeInteger(end) || end <= 0 || end > 19) return undefined;
  if (shift < 0 && /[^0]/.test(digits.slice(end))) return undefined;
  const magnitude = shift < 0 ? digits.slice(0, end) : digits + "0".repeat(shift);
  return sign === "-" ? "-" + magnitude : magnitude;
}

/**
 * Optional clears become `null`; required blanks keep their existing zero.
 * Integers outside JS's safe range travel as exact strings. Forward text
 * that is not a representable integer unchanged for server validation.
 */
export function parseNumberDraft(
  typeHint: string,
  raw: string,
  integer = false,
): number | string | null {
  const trimmed = raw.trim();
  if (trimmed.length === 0) return isOptionTypeHint(typeHint) ? null : 0;
  if (integer) {
    const exact = exactIntegerText(trimmed);
    if (exact === undefined) return raw;
    const n = Number(exact);
    return Number.isSafeInteger(n) ? n : exact;
  }
  const n = Number(raw);
  return Number.isNaN(n) ? raw : n;
}
