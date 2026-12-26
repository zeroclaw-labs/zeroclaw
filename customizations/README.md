# Personal extensions

This directory is the home for optional 0x1337Claw features. Nothing here
is loaded automatically. Put visual changes in [branding](../branding/README.md).

Start with a concrete need. Prefer an existing provider, channel, tool,
skill or configuration mechanism from the [architecture map](../docs/book/src/contributing/architecture-map.md).
Create a subdirectory only when its first feature exists.

For each extension, document its purpose, entry point, required permissions,
data sent outside the machine, opt-in steps, a small behavior test and how to
disable it. Use sanitized examples. Keep real credentials, personal prompts
and live workspace data outside the repository. Avoid copying upstream code
or maintaining a second set of runtime defaults.
