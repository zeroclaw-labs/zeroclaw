# Web App

The Web App channel runs its own small HTTP server inside the ZeroClaw daemon
and serves a chat web app plus a JSON API on its own port. Messages travel
directly between your browser and the ZeroClaw host; no third-party server
stores them. The channel speaks plain HTTP only: bind it to loopback, or put
a TLS-terminating reverse proxy in front (see
[Behind a reverse proxy](#behind-a-reverse-proxy)).

Use this channel when you want a private, self-hosted chat that does not
depend on a messaging platform. It is completely separate from the
ZeroClaw gateway/dashboard: no admin functions are reachable through it.

## Who can talk to the agent

{{#peer-group webapp}}

A user is a handle matching `^[a-z0-9][a-z0-9_-]{0,31}$` (for example `alex`).
Handles are granted through `peer_groups`, like every other channel; removing
someone from the group blocks their new requests. An open stream can finish
its current batch of events before it checks access again.

## Prerequisites

- A ZeroClaw build with the `channel-webapp` feature enabled.
- Reachability: the browser must be able to reach the app, either directly at
  `listen_addr` (loopback, or a network you trust such as WireGuard) or
  through a reverse proxy (see
  [Behind a reverse proxy](#behind-a-reverse-proxy)).

## Configure the channel

{{#config-fields channels.webapp}}

{{#config-where channels webapp}}

Bind the channel to an agent via that agent's `channels` list, using the
composite key `webapp.<alias>` (for example `webapp.home`).

```toml
[channels.webapp.home]
enabled = true
listen_addr = "127.0.0.1:8095"

[peer_groups.webapp_home]
channel = "webapp.home"
external_peers = ["nick"]
```

## Behind a reverse proxy

The app uses only relative URLs, so a reverse proxy can serve it under a path
prefix. The proxy must strip the prefix before passing requests on, and must
not buffer the live-update stream. The channel sends `X-Accel-Buffering: no`
on that stream for nginx; other proxies need their equivalent setting.

```nginx
location /nick/ {
    proxy_pass http://127.0.0.1:8095/;   # trailing slash strips /nick/
    proxy_http_version 1.1;
    proxy_read_timeout 1h;      # the live-update stream stays open
}
```

Terminate TLS at the proxy and keep the hop from the proxy to the channel on
loopback or a network you trust: between proxy and channel, messages and
device tokens are unencrypted, and a copied device token works until the
device is revoked.

nginx redirects `/nick` to `/nick/` itself. The app must be opened with the
trailing slash so its relative URLs resolve under the prefix.

Behind a proxy, every client appears to come from the proxy's address, so the
pairing rate limit (10 failed attempts per 10 minutes) applies to all clients
together rather than per client.

## Pair a device

Pairing uses one-time codes; there are no accounts or passwords.

```sh
zeroclaw channel webapp-pair --alias home --user nick
```

The command prints where to enter the code, plus the code itself, valid for
15 minutes and single use. Open the app's address in a browser, give the
device a name, and you are in.

Manage devices with:

```sh
zeroclaw channel webapp-devices --alias home
zeroclaw channel webapp-devices --alias home --revoke <device_id>
```

## Privacy notes

- The channel serves plain HTTP. On loopback only the host sees the traffic;
  on any other address, messages and device tokens cross the network
  unencrypted unless a reverse proxy terminates TLS for you.
- Message history lives in a SQLite file under the data directory
  (`channels/webapp/<store>.db`, where `store` defaults to the alias). Each
  message is kept for a retention window (default 24 hours; 1 hour to 7 days,
  adjustable in the app menu) that starts when the message is first delivered
  to any device; messages no device has received yet are kept.
- Renaming the channel (`zeroclaw channels rename webapp home work`) pins
  `store` to the old alias, so paired devices and history follow it. If you
  then create a new channel under the old alias, give it its own `store`:
  two channels never share one, and the daemon skips both until they differ.

## Not yet supported

- Agents cannot schedule cron announcements to web chat: the cron tool
  schema still rejects `webapp` as a delivery target until an ADR-016
  exception moves it. Schedule elsewhere for now.
