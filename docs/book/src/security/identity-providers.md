# Identity providers

ZeroClaw signs people in through OpenID Connect, and it is strict about the access token a provider issues. Most providers need settings changed, and some don't work yet. This page lists what a provider needs, the providers tested with v0.9.0 pre-release builds, the ones known not to work yet, and the current limitations. Only the providers under [Tested providers](#tested-providers) are known to work. To configure a provider, see [OIDC](./authentication.md#oidc) and [Dashboard sign-in](./authentication.md#dashboard-sign-in).

The daemon verifies every access token with the same rules, whether it arrives through dashboard sign-in or from a native client (`zerocode`, or a token from `zeroclaw oidc login`), so a provider whose access token is refused is refused everywhere. `zeroclaw oidc login` and `zeroclaw oidc token` only fetch a token and print it. A sign-in that succeeds there doesn't show that the daemon accepts the token.

## What a provider needs

- **Discovery.** `<issuer>/.well-known/openid-configuration` must name exactly the configured `issuer`, trailing slash included.
- **PKCE with S256, for browser sign-in.** Dashboard sign-in, `zeroclaw oidc login --browser` and the gateway's browser enrollment need the discovery document to list `S256` in `code_challenge_methods_supported`. They refuse an issuer that leaves the field out, because a missing field means no PKCE, and `plain` is never accepted. The device grant and `client_credentials` don't read this field.
- **The device grant, for `zerocode` and `zeroclaw oidc login`.** `zerocode`, and `zeroclaw oidc login` without `--browser`, sign in with the Device Authorization Grant (RFC 8628), so the provider must offer it and list `device_authorization_endpoint` in discovery. Dashboard sign-in doesn't use it.
- **An access token ZeroClaw can verify,** through one of the two `validation` modes:
  - `jwks`: an RFC 9068 JWT access token, with the header `typ` `at+jwt` (or `application/at+jwt`), signed with RS256 or ES256. It must carry `iss`, `aud`, `exp`, `iat` and `jti`, and name its client in `client_id` (for a person's token, `azp` is accepted instead). Every key in the issuer's key set needs its own `kid`. By default a JWT typed `JWT` or with no `typ`, which is what many providers issue, is refused, because it can't be told apart from an ID token.
    - **Untyped access tokens.** Set `require_at_jwt = false` to accept a header with no `typ` or `typ` `JWT`. Such a token's `aud` must be exactly the configured `audience`: one string, or an array holding only that value. `audience` must also be an API identifier that no client signs in as: not the entry's `client_id`, not a declared client, and not a client of another entry for the same issuer. Configuration that breaks this rule is refused. An ID token must name the client it was issued to in `aud`, and it may list other audiences too, so the two rules together keep ID tokens out. You must also make sure nobody signs in at the provider *as* the API registration itself, which ZeroClaw can't check. Any other header `typ`, a `nonce`, an `events` claim (which marks a security event token such as a back-channel logout token), and non-access purpose markers are still refused.
    - **Other claim names.** `client_id_claim` names the claim that holds the client (`cid` for Okta, `azp` for Entra ID v2.0 tokens), and `token_id_claim` names the token identifier (`uti` for Entra ID). A declared claim has no fallback, and a `client_id` or `azp` that disagrees with it is refused. Both apply to `jwks` only.
    - **Human-only sign-in.** For an untyped token or a custom client claim, set `actor_claim_marks = "human"` and point `actor_claim` at a signed, nonblank string the issuer supplies only for a person. Entra supplies delegated scopes in `scp`, and Okta supplies the user ID in `uid`.
    - **People and services sharing an app.** Configure `actor_claim` and `actor_claim_values` to match the issuer's signed string for each kind of token. Entra's API registration can request the optional `idtyp` access-token claim with `include_user_token`. In that provider's ZeroClaw settings, use `actor_claim = "idtyp"` and `actor_claim_values = { app = "service", user = "human" }`. Leave a shared app out of both `interactive_clients` and `service_clients`. Map its service permissions through `service_profile_map` and its users' roles through `profile_map`. A missing, unknown, or non-string value denies sign-in, as does a value that conflicts with a client declaration. [Microsoft's optional claims reference](https://learn.microsoft.com/en-us/entra/identity-platform/optional-claims-reference).
  - `introspection`: RFC 7662 token introspection whose answer carries `active: true`, `token_type: Bearer`, the configured `audience` and a `client_id`. The discovery document must list `introspection_endpoint`. This mode needs the entry's `client_secret`.
    - **Answers without `token_type`.** RFC 7662 makes `token_type` optional, and providers built on fosite, such as Pocket ID, leave it out. Such an answer is accepted only for the entry's own sign-in token: `audience` is also the entry's client, and that client is listed in `interactive_clients`. The answer's `client_id` must be that client, and its `aud` must be that client, optionally together with the configured `issuer` and nothing else. The token itself must also prove that it is an access token: an RFC 9068 JWT typed `at+jwt` that passes the same checks as `jwks` mode, against the issuer's key set. Opaque tokens, such as refresh tokens, and JWTs typed `JWT` are refused. An answer that does carry `token_type` must still say `Bearer`.
- **Nothing that marks it as another kind of token.** In either mode, the token (or the introspection answer) must not carry a `nonce` claim. A `typ` or `token_use` claim, if present, must name an access token: `typ` `Bearer` or `at+jwt`, and `token_use` exactly `access`.
- **The audience.** The access token's `aud` must contain the configured `audience`.
- **Roles or groups in the token.** The values at `claim_path` must be in the access token (or the introspection answer). ZeroClaw requests only `openid` unless the entry sets `scopes` (for the device grant and browser sign-in) or `service_scopes` (for `client_credentials`), so a provider that releases groups only for another scope needs that scope listed there. Otherwise, map people one by one, for example with `claim_path = "sub"`.
- **Client authentication by request.** The authorization-code exchange (dashboard sign-in, `zeroclaw oidc login --browser` and the gateway's browser enrollment) sends the `client_secret` in the form body (`client_secret_post`). Introspection, the device grant and `client_credentials` send it with HTTP Basic (`client_secret_basic`). A provider that accepts only the method registered for a client may need a separate `[oidc.<alias>]` entry and client for the device grant or `client_credentials`. Dashboard sign-in with `introspection` can't be split that way: one client makes both the exchange and the introspection call, so it has to accept both methods.
- **Access-token lifetime.** Browser dashboard sign-in does not use refresh tokens, so a dashboard client needs a working-session access-token lifetime (such as one to eight hours) before users sign in again. For device-bound clients (`zerocode`) with `[oidc.<alias>] device_refresh = true` and `[secrets] encrypt = true`, keep access tokens short (for example, five to fifteen minutes) and let the IdP's refresh and session lifetime govern the device session; ZeroClaw never requests `offline_access` implicitly.

## Tested providers

Each provider below signed in an administrator and a member account through dashboard sign-in, with the profiles their claims map to. On the bearer path, the same provider's ID token, refresh token, and an access token issued to another of its clients were each refused. The tests ran against v0.9.0 pre-release builds in October and November 2026. Keycloak was tested with the gateway on plain HTTP and on its own TLS listener, and with `zerocode` and `zeroclaw oidc login`. Zitadel and Authelia were tested with dashboard sign-in only. Pocket ID was tested in December 2026 with dashboard sign-in only, with one account. Its refusals of other tokens are covered only by unit tests that reproduce its introspection answers.

| Provider | Version tested | `validation` |
|---|---|---|
| [Keycloak](#keycloak) | 26.8.0 | `jwks` or `introspection` |
| [Zitadel](#zitadel), self-hosted | v4.20.1 | `introspection` |
| [Authelia](#authelia) | 4.39.28 | `jwks` |
| [Pocket ID](#pocket-id) | v2.19.3 | `introspection` |

### Keycloak

- Turn on the client's RFC 9068 access-token header (`access.token.header.type.rfc9068 = true`) and require PKCE `S256`.
- Add an audience mapper that puts the configured `audience` in the access token.
- Add a group membership mapper with the token claim name `groups`, without full paths, for `claim_path = "groups"`.
- The tested client also had a hard-coded `client_id` claim mapper. Without one, see [Keycloak access-token client attribution](./authentication.md#keycloak-access-token-client-attribution).
- For `introspection`, also add an audience mapper with the client's own client ID. Keycloak 26.6.2 and later answer introspection as inactive for a token that doesn't name the asking client.
- **Access-token lifespan and device refresh:**
  - For device-bound clients (`zerocode`) with `[oidc.<alias>] device_refresh = true` and `[secrets] encrypt = true`, keep Keycloak's short access-token lifespan (the 5-minute default, or 5 to 15 minutes) rather than stretching it to hours. Short access tokens bound offline `jwks` exposure so disabling a user or ending their session in Keycloak takes effect within one access-token lifetime, without requiring introspection.
  - For browser dashboard sign-in, which never uses refresh tokens, use a working-session access-token lifespan (such as one to eight hours) on the dashboard client, or keep a separate `[oidc.<alias>]` entry and Keycloak client for dashboard sign-in.
- **SSO Session Idle and SSO Session Max:** Without `offline_access`, Keycloak binds each refresh token to the user's SSO session. Realm (or client override) **SSO Session Idle** and **SSO Session Max** therefore set how long a `zerocode` device stays signed in across proactive refreshes and laptop sleep/resume. Ending the SSO session or disabling the user in Keycloak causes the daemon's next `auth/refresh` call to fail closed and delete the grant, forcing one interactive sign-in.
- **`offline_access` semantics:** ZeroClaw never adds `offline_access` implicitly. Adding `"offline_access"` to `[oidc.<alias>].scopes` tells Keycloak to issue an offline refresh token that outlives the SSO session and follows **Offline Session Idle** and **Offline Session Max** instead of the normal SSO session timeouts. Request `offline_access` only when you intentionally want device sessions to survive SSO logout and SSO idle expiry, and note that offline sessions must be revoked separately from SSO sessions in Keycloak.
- **Refresh-token rotation:** Turning on **Revoke Refresh Token** in Keycloak (single-use refresh tokens, with **Refresh Token Max Reuse** left at `0`) is recommended; both rotating and non-rotating refresh tokens are supported. Because the daemon is the sole owner of each device's refresh token, serializes refreshes single-flight, and stores each rotated token durably before releasing the new access token, multiple `zerocode` windows or reconnects on the same device do not trip reuse detection. If a refresh exchange has an unknown outcome (such as a daemon crash mid-request), the daemon retries at most once; if Keycloak rejects the old token on reuse detection, the daemon deletes the grant and `zerocode` falls back to one interactive sign-in.

### Zitadel

- Create a Web application whose authentication method is Code (HTTP Basic) or Post. Both were tested. Don't pick the PKCE method: it creates a client without a secret, and `introspection` needs one. ZeroClaw sends a PKCE challenge with either.
- Give each person a role in the project. The tested project also had role assertion turned on.
- Set `audience` to the project ID and `claim_path = "urn:zitadel:iam:org:project:roles"`.
- `jwks` doesn't work: Zitadel's access tokens are opaque, or JWTs typed `JWT`.

### Authelia

- Register the client with `token_endpoint_auth_method: client_secret_post`, `access_token_signed_response_alg: RS256` and PKCE `S256`. The default `client_secret_basic` fails the code exchange.
- Set the client's `audience` to the configured `audience`, with `requested_audience_mode: implicit`. Authelia's default, `explicit`, adds an audience only when the client asks for one, and ZeroClaw doesn't.
- Map people one by one (`claim_path = "sub"`). Authelia's group claim needs a `groups` scope. It can now be requested with `scopes = ["openid", "groups"]`, but that hasn't been tested with Authelia.
- `introspection` hasn't been tested since answers without `token_type` were accepted. Authelia's introspection answer has no `token_type`, so it can only pass under the rules in [Answers without `token_type`](#what-a-provider-needs): `audience` must be the entry's own client, listed in `interactive_clients`.
- Authelia serves its issuer over HTTPS only, so its certificate must chain to a certificate authority the daemon trusts (see [Limitations](#limitations-in-v090)).

### Pocket ID

- Create a confidential client with PKCE, for example `zeroclaw`, with the callback URL `<dashboard origin>/oidc/callback`.
- Use `validation = "introspection"`, and set `client_id` and `audience` to that client. List it in `interactive_clients`. Pocket ID's introspection answer has no `token_type`, so ZeroClaw accepts it only for the entry's own sign-in token (see [Answers without `token_type`](#what-a-provider-needs)).
- Pocket ID adds its own issuer to the `aud` of access tokens granted `openid` or another identity scope, so the answer's `aud` is `[<client>, <issuer>]`. That is accepted.
- Map people one by one (`claim_path = "sub"`).
- `jwks` wasn't tested.

```toml
[oidc.pocketid]
issuer = "https://pocket-id.example"
client_id = "zeroclaw"
client_secret = "<the client's secret>"
audience = "zeroclaw"
validation = "introspection"
interactive_clients = ["zeroclaw"]
claim_path = "sub"

[gateway.dashboard_sign_in]
oidc = ["pocketid"]
```

## Known not to work yet

These were tested and have no configuration that works in v0.9.0:

- **Dex** (v2.46.1). Its JWT access tokens have no `typ` in their header and carry the sign-in nonce, and its introspection marks tokens `token_use: access_token` while answering for its ID tokens the same way. Accepting that would let an ID token be used as an access token, so it stays refused.
- **Authentik** (2026.8.5). Its access token is typed `JWT` and carries the sign-in nonce, and its introspection answer has no `token_type`. An answer without `token_type` is accepted only for a token typed `at+jwt`, so that doesn't help.
- **Logto** (1.45.0, tested with `zeroclaw oidc login` and not with the dashboard). Its access tokens for people are opaque unless the token request names an RFC 8707 `resource`, which ZeroClaw doesn't send yet. So people can't sign in. A Logto service client using `client_credentials` works only with a default API resource set and Logto's signing key rotated to RSA: its default key signs with ES384, which ZeroClaw doesn't verify.

Not tested. Going by their documentation, published discovery documents and source, these aren't expected to work yet:

- **Amazon Cognito.** Its discovery document doesn't list `S256`, its access tokens have no `typ` in their header, and it has no introspection endpoint.
- **Ory Hydra** (v26.2.0). Its JWT access tokens are typed `JWT`, and its introspection is served only on its admin port and isn't in discovery.

Any other provider, hosted or self-hosted, hasn't been tested. Check it against [What a provider needs](#what-a-provider-needs). The usual blockers are access tokens that aren't typed `at+jwt` and whose audience can't be separated from every client (see untyped access tokens above), opaque tokens without introspection, and discovery that doesn't advertise `S256`.

## Limitations in v0.9.0

- **No RFC 8707 `resource` parameter.** Providers that issue a verifiable access token only for a named resource, such as Logto, can't sign people in yet.
- **No private certificate authority per provider.** The issuer's TLS certificate must chain to a certificate authority the daemon already trusts. There's no setting to add one for a single provider.
- **The CLI's gateway admin commands don't work when the gateway serves TLS itself** ([#12091](https://github.com/zeroclaw-labs/zeroclaw/issues/12091)).
  - The affected commands are `zeroclaw gateway get-paircode` in every form, `zeroclaw sop pending`, `logs`, `approve` and `deny`, and `zeroclaw gateway restart`.
  - They always connect over plain `http://`, so with `[gateway.tls]` enabled they fail with "Failed to connect to gateway".
  - `zeroclaw gateway restart` reads that failure as "no gateway running" and tries to start a second one on the same address.
- **A provider outage when a session is verified again signs dashboard users out** ([#12096](https://github.com/zeroclaw-labs/zeroclaw/issues/12096)).
  - The gateway verifies a signed-in session's token again:
    - at each introspection revalidation deadline (`revalidation_secs`);
    - after a configuration reload, in either `validation` mode;
    - when its grants check fails because the policy changed (a change to `[oidc]`, `[users]`, `[permission_profiles]` or `security.trust_daemon_uid`).
  - If the provider can't be reached then, or answers with an error, the session ends. It fails closed: nothing is admitted that shouldn't be.
  - The dashboard reports the session as expired. The gateway logs the real cause as `dashboard session ended: verifying its token again failed`.
  - Users sign in again once the provider is back.
  - Without a reload or a policy change, a `jwks` session isn't verified again. It keeps its verified identity until its token or the session expires, however long the provider is down.
  - The five-minute key cache matters only for a token that is presented fresh, such as a new `zerocode` connection. That token is verified from cached keys for up to five minutes after the last key fetch, and refused after that until the provider answers. A reload or a policy change starts with no cached keys.
- **A scoped account's dashboard chat lasts only as long as its connection.** Reloading the page, leaving the chat, or a dropped connection ends the conversation, and a new chat starts a new one. The transcript is kept, but the dashboard can't reopen it. See [Dashboard sign-in](./authentication.md#dashboard-sign-in).
