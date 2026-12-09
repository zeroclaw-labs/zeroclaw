# wit/v0 — zeroclaw:plugin@0.x

Status: **Experimental** — This version is currently experimental and can be freely modified until the Component Model ABI ships; no `wit/v0/.frozen` marker is present.

Gated behind the `plugins-wit-v0` feature (see `@unstable` annotations).

**Stability fence**: `wit/v0/.frozen` does not yet exist. It is created in a
dedicated PR when `zeroclaw-plugins` ships the first 0.1.0 stable release with
the Component Model path enabled. After that point only additive changes via
`@since(version = 0.x.0)` are accepted in this directory. See `wit/VERSIONING.md`
for how to create a stabilizing PR.

The experimental `observer-plugin` world exports one post-turn callback with a
typed outcome, elapsed milliseconds, and optional token counts. It has no host
imports. This defines the component ABI; runtime subscription and delivery are
tracked in [#10574](https://github.com/zeroclaw-labs/zeroclaw/issues/10574).
Before freezing this world, decide whether observers need a bounded turn
identifier or agent/channel attribution. Adding fields to a frozen record
requires a new compatible contract. During observer admission, the host must
reject components that request extra imports, including WASI services.
