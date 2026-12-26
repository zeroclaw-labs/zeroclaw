# Languages in 0x1337Claw

The maintainer normally works in German. Write repository documentation in
English and keep runtime strings in their owning catalogues.

| Surface | Edit here |
| --- | --- |
| Product name and theme | [Brand settings](branding/brand.toml) |
| Runtime and CLI | [Fluent catalogues](crates/zeroclaw-i18n/locales) |
| ZeroCode | [App catalogues](apps/zerocode/locales) |
| Dashboard | [Web translations](web/src/lib/i18n.ts) |
| Technical documentation | [English book](docs/book/src) |

The distribution applies branding to exported copies. Keep protocol IDs,
command names and translation keys stable. Never edit generated translations
by hand. Use the [localization guide](docs/book/src/maintainers/docs-and-translations.md)
for catalogue generation. Publishing translations or updating the upstream
translation repository is a separate operation requiring explicit approval.
