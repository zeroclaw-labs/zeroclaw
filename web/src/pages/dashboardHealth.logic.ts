// Status colours for the dashboard's component-health and channel cards, split
// out of the page so the mapping stays unit-testable without a renderer.
//
// `/api/channels` reports `unavailable` for a channel type this build was
// compiled without. That is not a failure, so it gets the card's own neutral
// styling rather than the error colour unrecognised values fall through to.

export function healthColor(status: string): string {
  switch (status.toLowerCase()) {
    case "ok":
    case "healthy":
      return "var(--color-status-success)";
    case "warn":
    case "warning":
    case "degraded":
      return "var(--color-status-warning)";
    case "unavailable":
      return "var(--pc-text-secondary)";
    default:
      return "var(--color-status-error)";
  }
}

export function healthBorder(status: string): string {
  switch (status.toLowerCase()) {
    case "ok":
    case "healthy":
      return "rgba(0, 230, 138, 0.2)";
    case "warn":
    case "warning":
    case "degraded":
      return "rgba(255, 170, 0, 0.2)";
    case "unavailable":
      return "var(--pc-border)";
    default:
      return "rgba(255, 68, 102, 0.2)";
  }
}

export function healthBg(status: string): string {
  switch (status.toLowerCase()) {
    case "ok":
    case "healthy":
      return "rgba(0, 230, 138, 0.05)";
    case "warn":
    case "warning":
    case "degraded":
      return "rgba(255, 170, 0, 0.05)";
    case "unavailable":
      return "var(--pc-bg-surface)";
    default:
      return "rgba(255, 68, 102, 0.05)";
  }
}
