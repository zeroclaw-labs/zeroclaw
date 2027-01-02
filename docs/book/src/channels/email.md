# Email

Two email channels depending on how you want inbound messages delivered.

## Who can talk to the agent

{{#peer-group email}}

## IMAP + SMTP (`email_channel`)

The general-purpose email channel. Polls IMAP for new messages and, when SMTP is configured, sends via SMTP. Works with Gmail, Outlook, Fastmail, self-hosted Postfix, and anything else that speaks IMAP/SMTP.

{{#config-fields channels.email}}

`password` (and `smtp_password` if you use a separate relay) are secrets:

{{#secret-config channels.email.<alias>.password}}

### Mail servers signed by a private CA

If the IMAP or SMTP server's certificate chains to an internal or corporate CA, set `tls_ca_cert_path` to the absolute path of a PEM file with that CA (a bundle is fine). It is trusted in addition to the bundled web PKI roots, for IMAP (the channel and the email tools) and for SMTP with `smtp_tls = true` or `smtp_starttls = true`; certificate and hostname checks stay on. The file follows the same rules as an MCP server's `tls_ca_cert_path`: absolute path (no `~`), a regular file of at most 1 MiB, and any problem with it fails the connection instead of falling back to the default roots.

```toml
[channels.email.<alias>]
tls_ca_cert_path = "/etc/zeroclaw/mail-ca.pem"
```

### Inbound-only mode (no SMTP)

`imap_host` is the only transport endpoint required. Leave `smtp_host` and
`from_address` unset (or blank) to give the agent read-write access to the
mailbox without the ability to send email:

- When the alias is bound to an agent, IMAP still runs: new mail is delivered to
  the agent and read/flag updates are written unless `observer_mode = true`.
- Every outbound send from this channel is refused with an `outbound email is
  disabled` error, so agent replies fail rather than leaving the mailbox.
  Surfaces that require real delivery (SOP approval routes, no-reply notices,
  escalations, text polls) treat the channel as unable to deliver and reject or
  skip it up front.
- Set both `smtp_host` and `from_address` to enable sending again; either one
  alone keeps the channel inbound-only and raises an
  `email_smtp_partially_configured` config warning naming the missing field.

The restriction is outbound-only. Pair it with a peer group (above) to control
who may address the agent, and with `observer_mode` if the mailbox must not be
mutated at all.

#### Tools-only: enable it, don't bind it

To use an IMAP mailbox as a pull-only tool, set `enabled = true` on the alias and
leave it out of every agent's `channels` list **and** out of every approval route
that would name it. Enabling the alias registers the `email_search` and
`email_read` tools. Binding it to an agent is one way to start the IMAP listener;
an SOP approval `request_route` / `escalation_route`, or an enabled agent's risk-
profile `approver_channel`, also starts it. A route may name the bare channel type
`email`; when exactly one email alias is enabled, that resolves to the alias. An
alias that only an approval route names stays live so approval replies can be
delivered, but it is not assigned to an agent for ordinary traffic.

The distinction matters for aliases with no SMTP configured (no `smtp_host` or
`from_address`), which are inbound-only: they can receive mail, but `send` refuses
to reply. If you bind such an alias, every inbound message from a sender your peer
group admits dispatches an agent turn. The agent tries to reply, `send` refuses,
and the reply fails, so you pay for a model turn on every email and get nothing
back.

```toml
[channels.email.myserver]
enabled = true          # registers the read-only tools
imap_host = "imap.example.com"
username = "user"
password = "..."        # leave smtp_host / from_address unset

[agents.example]
channels = ["telegram.home"]   # any bound channel; email alias deliberately absent
```

Watch out for the fallback. The alias is only left unbound when at least one agent,
anywhere in the config, declares a non-empty `channels` list. If no agent declares
any bindings, ZeroClaw falls back to the legacy behavior: it starts every enabled
channel under the default agent (the agent named `default`, otherwise the first
alphabetically). In an email-only config, that means the IMAP listener starts anyway
and you pay the per-email turn cost described above. To keep the alias tools-only,
make sure some agent binds at least one other channel, as in the example where
`agents.example` binds `telegram.home`, and also leave the alias out of SOP
approval `request_route` / `escalation_route` values and every enabled agent's
risk-profile `approver_channel` (including a bare `email` route when only one
email alias is enabled).

### Gmail gotchas

- **App passwords required** if 2FA is on. Regular account password is rejected.
- **"Less secure app access" is gone**: app password is the only path.
- Consider the Gmail Push channel below for real-time delivery instead of polling.

### Outlook / Office 365

Office 365 accepts SMTP submissions on `smtp.office365.com:587` with STARTTLS only, not on port 465. Set:

```toml
[channels.email.<alias>]
imap_host = "outlook.office365.com"
imap_port = 993
smtp_host = "smtp.office365.com"
from_address = "bot@example.invalid" # Replace with the sending mailbox.
smtp_port = 587
smtp_starttls = true
```

With `smtp_starttls = true` the connection starts in plain text and must be upgraded with STARTTLS before any credentials are sent; if the server refuses the upgrade, the send fails. It takes precedence over `smtp_tls`. SMTP signs in with the password (or `smtp_username` / `smtp_password`), so SMTP AUTH must be enabled for the mailbox; the `oauth2` block applies to IMAP only.

`password` (and `smtp_password`) are secrets:

{{#secret-config channels.email.<alias>.password}}

## Gmail Push (`gmail_push`)

Real-time delivery via Google Cloud Pub/Sub, no polling.

{{#config-fields channels.gmail_push}}

`oauth_token` and `webhook_secret` are secrets:

{{#secret-config channels.gmail_push.<alias>.oauth_token}}

A `webhook_secret` that begins with `enc2:` or `enc:` is read as stored
ciphertext, not as the secret itself, and normally stops the config from
loading. Choose a secret without either
prefix, or store an existing one in 1Password and set `webhook_secret` to its
`op://vault/item/field` reference.

### Setup

1. Create a Google Cloud project, enable Gmail API and Pub/Sub API
2. Create a Pub/Sub topic the Gmail service can publish to, set it as `topic`
3. Configure a non-empty `webhook_secret` and point your Pub/Sub push subscription
   endpoint at `https://<your-gateway-host>/webhook/gmail?token=<webhook_secret>`
   (or send `Authorization: Bearer <webhook_secret>` from an authenticating proxy).
   Requests to `/webhook/gmail` fail closed with HTTP `401` when `webhook_secret`
   is empty.
   For multiple mailboxes, give each mailbox its own topic and push subscription.
   Set each alias's `topic` to that mailbox's topic. Point its subscription at
   `/webhook/gmail/<alias>` and supply that alias's webhook credential.
   Subscriptions on one topic each receive a copy of every notification.
   The bare path returns HTTP 409 when it cannot select a single mailbox.
4. Authorize the agent's Gmail access and store the resulting token via the secret path above.
5. For ZeroClaw to register the Gmail watch at startup, set `webhook_url` to the
   gateway URL for that alias, without the secret. Configure the push destination
   separately in Pub/Sub. With an empty `webhook_url`, arrange the initial watch
   before expecting notifications.
6. Start the channel listener. The gateway returns HTTP 503 when the listener is
   unavailable, busy, or takes longer than eight seconds to confirm delivery.
   The listener continues accepted work after this deadline. Pub/Sub can retry.

The listener checks each message's Gmail label IDs when it fetches the message.
By default, only messages with the `INBOX` label can reach the agent.
If you set several IDs in `label_filter`, any one of them can match.
Set `label_filter = []` to accept all labels. Sender rules still apply.

The daemon keeps the Gmail history ID in memory when you rotate only the
webhook secret. Restarting the process, disabling the mailbox, or changing the
alias, owning agent, OAuth token, topic, or label filter starts a new history.
Without an initial watch response, the first notification sets the starting
history ID. ZeroClaw does not fetch earlier mail from that notification.

Gmail Push sends through the Gmail API using its own `oauth_token`, independently
of SMTP. Omitting `smtp_host` and `from_address` disables sending only for an
IMAP+SMTP `[channels.email.<alias>]` block, not for Gmail Push.

---

## Reply threading

Both email channels thread replies using `In-Reply-To` and `References` headers so conversations stay grouped in whatever client the sender uses.

### Quoting the original

Set `quote_original = true` on an IMAP+SMTP channel to have each reply quote the message it answers below the agent's text, the way mail clients do: an "On <date>, <sender> wrote:" line, then the original as `>` lines in the plain-text part and a blockquote in the HTML part. The channel remembers the last 256 messages it received since it started (each quoted up to 20,000 characters), so a reply to a message from before a restart, or to one it never received, goes out without a quote. Off by default.

## Outbound body format

Agent replies are sent as `multipart/alternative` with both a plain-text and an HTML part by default. The HTML part is the Markdown-rendered body; the plain-text part is the raw body text. Mail clients that prefer plain text will select the plain-text alternative automatically.

To send plain text only (no HTML part, for clients or setups that prefer it), set the channel's `html_body` field to `false`.

When attachments are present the body alternatives are wrapped in an outer `multipart/mixed`.

The HTML part is built from Markdown structure only, because the agent's text can be steered by the mail it answers:

- Raw HTML inside the Markdown is not sent as markup: inline tags are dropped (their text stays), `<br>` becomes a line break, and a raw HTML block is shown as text.
- Images are kept only when they are inline attachments (`cid:`) or `https` URLs on `html_image_domains`; any other image is reduced to its alt text. A remote image is fetched by the reader's mail client, so an arbitrary one could carry data out in its URL.
- Links are kept for `http`, `https`, `mailto` and `tel` targets only.

```toml
[channels.email.assistant]
html_image_domains = ["example.com"]   # also covers www.example.com
```

## Attachment handling

Inbound attachments that are neither images nor audio (PDFs, spreadsheets, text files and so on) are saved under the channel's workspace as `<workspace>/email_files/<message-key>_<n>_<filename>`, where the key is a short form of the Message-ID plus a hash of it, the same layout as `telegram_files/` and `matrix_files/`. The message the agent receives carries one `[Document: <filename>] <path>` line per saved file, so the agent can open it later with the `file_read` tool. Text attachments are saved too, even when the email also has a body.

Filenames are taken from the `Content-Disposition` header first, falling back to the `Content-Type` `name` parameter. Any directory part and leading dots are removed, long names are shortened so the whole saved name fits in 255 bytes, and an existing file is never replaced. Only mail from an allowed sender is saved. If `email_files/` resolves outside the workspace (for example through a symlink), nothing is saved and the email reaches the agent as it did before files were saved; a file that fails to write is handled the same way.

Images and audio are not saved; they go through the media pipeline. Saved files are not cleaned up automatically. `max_attachment_bytes` still bounds the total size accepted per email.

Outbound attachments are sent from the bytes supplied with each attachment. The Email channel treats the attachment filename as display metadata, not as a local path. Integrations that intentionally send a local file must validate or constrain the path and load it explicitly with `MediaAttachment::from_file` before sending.

## Rate and volume limits

Email isn't optimised for conversational latency. Expect:

- IMAP poll latency: `poll_interval_secs` (default 60 s). Lower at the cost of server load; some providers rate-limit aggressive polling.
- SMTP send: subject to your provider's daily-send quota (Gmail: 500/day for free accounts, 2000/day for Workspace).

## Safety

Email has no auth at the protocol level beyond SMTP's envelope; anyone can claim to be anyone. Gate inbound senders with a peer group (above) before exposing the agent to an inbox that receives public mail.

The IMAP channel drops mail marked as automatic by an `Auto-Submitted` header other than `no`, `Precedence: bulk`, `list` or `junk`, or a `List-Id` or `List-Unsubscribe` header. These messages are dropped before the peer-group check, including mail from an allowed sender. This reduces automatic reply loops. Automatic mail without these headers and mail received through Gmail Push can still start agent turns.

Each automatic-mail drop is logged as a `skip` event with `reason` set to `auto_submitted`, `precedence` or `mailing_list`. Other mail from a sender outside the peer group is logged as a `reject` event with `reason = "not_allowlisted"`. Both records carry `channel`, `alias` and `sender`. The subject of a dropped message is omitted to keep its content out of these logs.
