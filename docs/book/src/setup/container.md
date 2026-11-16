# Docker & Containers

Run Neuro in Docker, Podman, Kubernetes, or any OCI runtime.

## Official images

Pushed to GitHub Container Registry (`ghcr.io`) on every stable release:

- `ghcr.io/dimaneuron/neuro:latest`: latest stable
- `ghcr.io/dimaneuron/neuro:v0.7.5`: pinned
- `ghcr.io/dimaneuron/neuro:debian`: Debian-based image (larger, broader glibc support)

Multi-arch: `linux/amd64`, `linux/arm64`.

> **Note on shell access:** The default `latest` image is intentionally distroless and does not include `sh`, `ash`, or `bash`. Use the `debian` tag if you need a shell inside the container (for example, to run `docker exec` for debugging).

## Alpine image (local build)

`Dockerfile.alpine` builds an opt-in Alpine image with statically linked musl binaries for `linux/amd64` and `linux/arm64`. It is not published to `ghcr.io`.

For the local platform:

<div class="os-tabs-src">

#### sh

```sh
docker build -f Dockerfile.alpine -t neuro:alpine \
  --build-arg NEURO_BUILD_ID="$(git rev-parse HEAD)" .
```

</div>

A build context carries no `.git` (`.dockerignore`), so that `--build-arg` is what
lets `neuro --version` name its commit; without it the image reports
`0.8.5 (unknown)`. Images published to `ghcr.io` are stamped by the release
workflow and need nothing passed by hand.

For a multi-platform registry image, create a builder once and push the manifest. If you already have a buildx builder selected, omit the first command:

<div class="os-tabs-src">

#### sh

```sh
docker buildx create --use --name neuro-multiarch
docker buildx build -f Dockerfile.alpine \
  --platform linux/amd64,linux/arm64 \
  --build-arg NEURO_BUILD_ID="$(git rev-parse HEAD)" \
  -t registry.example.com/neuro:alpine \
  --push .
```

</div>

The bundled Compose example builds the image for the current platform:

<div class="os-tabs-src">

#### sh

```sh
docker compose -f docker-compose.yml -f docker-compose.alpine.yml up --build
```

</div>

Compose passes no build args here, so an image built this way reports `0.8.5
(unknown)`; the published `ghcr.io` image the default compose file pulls is
stamped by the release workflow.

The Alpine image uses the same `/neuro-data` mount, schema-mirror environment variables, dashboard path, and gateway port as the existing images.

## Minimum run

<div class="os-tabs-src">

#### sh

```sh
docker run -d \
  --name neuro \
  -v neuro-data:/neuro-data \
  -p 42617:42617 \
  ghcr.io/dimaneuron/neuro:latest
```

</div>

The official image already binds `[::]` with `allow_public_bind = true` and
`require_pairing = false` baked into its default config, so this direct
`docker run` example is reachable out of the box. The Compose examples below
still pin both gateway bind settings so persisted or custom configs cannot
silently restore a loopback-only listener.

The image expects persistent state at `/neuro-data`. On first run, it bootstraps a default config: you still need to run quickstart before it's useful:

<div class="os-tabs-src">

#### sh

```sh
docker exec -it neuro neuro quickstart
```

</div>

## Running zerocode (the TUI)

The image ships the [zerocode](../zerocode/overview.md) terminal interface alongside the `neuro` binary. The default entrypoint is `neuro`, so launch zerocode by overriding it with `--entrypoint zerocode` and an interactive TTY (`-it`). Both published image variants carry it:

<div class="os-tabs-src">

#### distroless (`:latest`)

```sh
docker run -it --entrypoint zerocode ghcr.io/dimaneuron/neuro:latest
```

#### debian

```sh
docker run -it --entrypoint zerocode ghcr.io/dimaneuron/neuro:debian
```

</div>

zerocode connects to a running Neuro daemon, so point it at one:

- **Same container's daemon:** run it against the container that already runs the daemon (`docker exec -it neuro zerocode`), which reaches the daemon over the local IPC socket.
- **A remote daemon:** connect over WebSocket Secure with `zerocode --connect wss://<host>:<port>`; see [Remote setup (WSS)](../zerocode/remote.md). This is the portable way to drive a containerized or remote daemon from your own terminal.

Persist `/neuro-data` (as in [Minimum run](#minimum-run)) so the config and identity zerocode reads are the same ones the daemon uses.

## Compose

A minimal `docker-compose.yml`:

```yaml
services:
  neuro:
    image: ghcr.io/dimaneuron/neuro:latest
    restart: unless-stopped
    ports:
      - "127.0.0.1:42617:42617"      # gateway, host loopback only
    volumes:
      - ./data:/neuro-data
    environment:
      # host selects the container interface; allow_public_bind acknowledges
      # the non-loopback listener and silences the startup warning.
      - NEURO_gateway__host=0.0.0.0
      - NEURO_gateway__allow_public_bind=true
```

After the container starts, run quickstart:

<div class="os-tabs-src">

#### sh

```sh
docker compose exec neuro neuro quickstart
```

</div>

Compose should set both {{#env-var-name gateway.host}} and
{{#env-var-name gateway.allow_public_bind}} explicitly. Publishing a port does
not make a gateway bound to `127.0.0.1` inside the container reachable, and
`allow_public_bind = true` acknowledges a public bind without selecting one.
Keeping the two overrides together also makes an existing volume or custom
config with localhost defaults behave consistently.

This changes exposure, so the examples publish on host loopback. Two separate
boundaries are involved and only one of them is enforced:

- `gateway.host = 0.0.0.0` selects the in-container interface. Docker bridge
  traffic does not arrive through container loopback, so this must stay
  `0.0.0.0` for a published port to reach the gateway at all.
- {{#env-var-name gateway.allow_public_bind}} is an acknowledgement, not a
  gate. When it is `false` the gateway logs a startup warning and binds
  anyway; setting it to `true` only silences that warning. Do not rely on it
  to keep a listener private.
- The Compose `ports:` mapping is the boundary that Docker actually enforces.
  `"127.0.0.1:42617:42617"` publishes to the container host only;
  `"42617:42617"` publishes on every host interface Docker is configured with.

The authentication boundary is {{#env-var-name gateway.require_pairing}}, which
defaults to `true` in the schema but is `false` in the image's baked config. With
pairing disabled the gateway answers unauthenticated requests on `/webhook`,
`/api/config`, `/api/memory`, `/api/browse`, and the session endpoints. To serve
other hosts, drop the `127.0.0.1:` prefix **and** enable pairing or put the
gateway behind an authenticating reverse proxy or tunnel.

### Rootless Compose with the Debian image

For rootless Docker or Podman Compose deployments that need shell tools inside
the container, use the current Debian image and bind a host data directory:

```yaml
services:
  neuro:
    image: ghcr.io/dimaneuron/neuro:debian
    container_name: neuro
    restart: unless-stopped
    ports:
      - "127.0.0.1:42617:42617"
    volumes:
      - ./data:/neuro-data
    environment:
      - NEURO_gateway__host=0.0.0.0
      - NEURO_gateway__allow_public_bind=true
    healthcheck:
      test: ["CMD", "neuro", "status", "--format=exit-code"]
      interval: 60s
      timeout: 10s
      retries: 3
      start_period: 10s
```

The current Debian image carries the packaged dashboard outside
`/neuro-data`, so the bind mount does not hide it and no
`gateway.web_dist_dir` override is needed. The gateway overrides use the
schema-mirror spellings shown by {{#env-var-name gateway.host}} and
{{#env-var-name gateway.allow_public_bind}}. They take precedence over a
persisted localhost-default config, and the loopback-scoped `ports:` mapping
remains the boundary that limits host-side reach.

## macOS: OrbStack vs Colima

macOS has no native Linux kernel, so every option (Docker Desktop, Podman, OrbStack, Colima) runs the container inside a lightweight Linux VM. For a Mac dev box, the two mac-native VMs worth comparing are OrbStack and Colima, both run the container with the same `docker run`/Compose commands above.

| | OrbStack | Colima |
|---|---|---|
| Engine | custom, tuned Linux VM (Apple Silicon optimized) | Lima VM + containerd/Docker |
| License | commercial, freemium (free personal use) | MIT (Lima underneath is Apache 2.0) |
| Interface | GUI app + CLI | CLI-first (`colima start/stop`), scriptable |
| Best when | minimal fuss, polished UX | everything OSS, config in code |

<div class="os-tabs-src">

#### OrbStack

```sh
# Provides the docker CLI:
brew install --cask orbstack
```

#### Colima

```sh
# docker CLI talks to colima's VM:
brew install colima docker docker-compose   # docker-compose = the Compose v2 plugin; install if you need `docker compose`
colima start --cpu 4 --memory 8   # add --network-address to expose the VM IP to macOS
```

</div>

Performance is comparable for typical dev workloads; the real differentiators are licensing (commercial vs OSS) and UX preference, not raw speed; benchmark both on your own machine if idle RAM or build throughput matters. Either way you drive the engine inside the VM with `docker`; systemd quadlets (below) are a Linux-host feature and don't apply on macOS.

## Podman & systemd quadlets

On a Linux server, the cleanest way to run the container long-term is a Podman **quadlet**: a declarative unit file that systemd turns into a real service. You get `systemctl` lifecycle, journald logs, auto-restart, and boot ordering with no daemon and no `--restart` hack, and the unit file is config you commit to git. This is the recommended server pattern; `docker run`/Compose are fine for a laptop.

A quadlet is a `*.container` file (siblings: `.pod`, `.volume`, `.network`, `.kube`, `.build`, `.image`). Podman's systemd generator reads it on every `daemon-reload` and writes a transient `.service`; you never author the `.service` yourself.

Rootful units live in `/etc/containers/systemd/`; rootless in `~/.config/containers/systemd/`.

`/etc/containers/systemd/neuro.container`:

```ini
[Unit]
Description=Neuro agent runtime
After=network-online.target
Wants=network-online.target

[Container]
# Pin a release in production; :latest is distroless (no shell — use :debian to exec a shell).
Image=ghcr.io/dimaneuron/neuro:latest
ContainerName=neuro
PublishPort=127.0.0.1:42617:42617
Volume=neuro-data:/neuro-data
# Published on host loopback only; drop the 127.0.0.1: prefix to serve other
# hosts, and enable pairing or a tunnel before you do. If you mount a
# localhost-default config, override both gateway.host and
# gateway.allow_public_bind together.
# Optional rolling-upgrade path — re-pull a newer image on (re)start and opt into `podman auto-update`:
Pull=newer
AutoUpdate=registry

[Service]
Restart=always

[Install]
WantedBy=multi-user.target default.target
```

Deploy (idempotent, safe to re-run; re-applying converges the running container, never duplicates it):

<div class="os-tabs-src">

#### sh

```sh
sudo cp neuro.container /etc/containers/systemd/
sudo systemctl daemon-reload      # generator turns .container into neuro.service
sudo systemctl restart neuro
```

</div>

Then onboard once, and manage it like any service:

<div class="os-tabs-src">

#### sh

```sh
sudo podman exec -it neuro neuro quickstart
systemctl status neuro
journalctl -u neuro -f
```

</div>

There is no `systemctl enable` step for generated units: the `[Install] WantedBy=` line is what brings it up on boot.

- **Version pinning vs `:latest`.** Pin a tag or digest (`Image=ghcr.io/dimaneuron/neuro:v0.7.5` or `...@sha256:...`) for reproducible, auditable deploys; upgrading is then a reviewable tag bump in the committed `.container` file. `Pull=newer` + `AutoUpdate=registry` instead give rolling upgrades, driven by `podman-auto-update.timer` (`sudo systemctl enable --now podman-auto-update.timer`). Pick reproducibility or currency; the deploy loop is the same either way.
- **Rootless variant.** Drop the file in `~/.config/containers/systemd/`, use `systemctl --user daemon-reload && systemctl --user restart neuro`, and run `loginctl enable-linger $USER` so it survives logout (same lingering note as [Service & daemon](../ops/service.md)).
- **WSL2.** Modern WSL2 runs systemd (`[boot] systemd=true` in `/etc/wsl.conf`, then `wsl --shutdown`), so this exact quadlet pattern works inside a WSL distro: no Windows-specific dialect.

## Config inside containers

The image expects config under `/neuro-data/.neuro/`. Mount your local config in:

<div class="os-tabs-src">

#### sh

```sh
docker run -d --name neuro \
  -v $(pwd)/my-config.toml:/neuro-data/.neuro/config.toml:ro \
  -v neuro-state:/neuro-data/workspace \
  -p 42617:42617 \
  ghcr.io/dimaneuron/neuro:latest
```

</div>

For container workloads, set `uri` on each `providers.models.<type>.<alias>` to a container-reachable address (e.g. `http://host.docker.internal:11434` for an Ollama server on the Docker Desktop host). The generic env-override mechanism can set the same field at runtime without editing the config:

{{#env-var container}}

See [Providers → Container-friendly overrides](../providers/configuration.md#container-friendly-overrides) for the grammar.

## Channels that poll (Telegram, email): just work

Outbound-initiated channels don't need any special container configuration. Telegram polling, IMAP, MQTT, Nostr relays: all pull; the container only needs egress.

## Channels that receive webhooks: need ingress

Discord, Slack, GitHub, and most webhook channels need inbound HTTP. Two options:

1. **Expose the gateway**: `-p 42617:42617` + reverse proxy with TLS in front, point the webhook URL at the public address
2. **Use a tunnel**: ngrok, Cloudflare Tunnel, or Tailscale Funnel; set the tunnel URL as the webhook target

Configure a tunnel by setting the top-level `[tunnel]` `tunnel_provider` (override env var: {{#env-var-name tunnel.tunnel_provider}}) to one of the supported providers and filling the matching `tunnel.*` block; the full provider list and per-provider fields are in the [Config reference](../reference/config.md#tunnel). The resulting public URL is what you point your webhook senders at.

## Kubernetes

Sample Kubernetes manifests are provided in the [`deploy-k8s/`](https://github.com/dimaneuron/neuro/tree/master/deploy-k8s) directory. Typical manifest fragment:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: neuro
spec:
  replicas: 1
  strategy:
    type: Recreate         # Neuro is single-instance per workspace
  template:
    spec:
      containers:
        - name: neuro
          image: ghcr.io/dimaneuron/neuro:v0.7.5
          ports:
            - containerPort: 42617
          volumeMounts:
            - name: data
              mountPath: /neuro-data
          # `containerPort` does not publish to the host; a Service or Ingress
          # governs exposure here. If you mount a localhost-default config,
          # override both gateway.host and gateway.allow_public_bind together.
      volumes:
        - name: data
          persistentVolumeClaim:
            claimName: neuro-data
```

**Scaling:** Neuro is single-writer per workspace. Don't scale horizontally; run one instance per agent.

## Re-authenticating after logout

If you log out of the web UI while running in a container, the existing paircode becomes invalid. Generate a new one to log back in:

<div class="os-tabs-src">

#### sh

```sh
docker exec -it neuro neuro gateway get-paircode --new
```

</div>

For Compose deployments, use `docker compose exec` instead:

<div class="os-tabs-src">

#### sh

```sh
docker compose exec neuro neuro gateway get-paircode --new
```

</div>

## Gotchas

- **macOS hostname quirks (Docker Desktop, colima, Rancher Desktop).** `host.docker.internal` works out of the box on **Docker Desktop** for macOS. On **colima**, it is only reachable if you installed with `colima start --network-address` (otherwise the container can't see the host at all; connect via the VM's gateway IP, usually `192.168.5.2`, or tunnel through a shared network). **Rancher Desktop** behaves like Docker Desktop for recent versions but has had `host.docker.internal` resolve-failures on older releases. If provider calls fail with `connection refused` to `host.docker.internal`, verify with `docker run --rm alpine getent hosts host.docker.internal`: empty output means the hostname isn't resolvable and you need an explicit IP.
- **Host-side services.** If a provider is Ollama on the host, `uri = "http://host.docker.internal:11434"` (under `[providers.models.ollama.<alias>]`) works on Docker Desktop. On Linux Docker you may need `--add-host=host.docker.internal:host-gateway`.
- **Memory persistence.** Agent memory (the SQLite `brain.db`) lives under the config directory at `/neuro-data/.neuro/agents/<alias>/workspace/memory/`, with shared instance databases under `/neuro-data/data/`. Mounting `/neuro-data` persists all of it; skip the volume and every restart loses conversation history.
- **Bind-mounting `/neuro-data`.** A host bind mount on `/neuro-data` replaces the entire image directory, including the default config and (previously) the dashboard bundle. The dashboard is now installed at `/usr/share/neurolabs/web/dist`, outside the mount, so a bind mount no longer hides it. On first run, mount an empty host directory and the container bootstraps a fresh config; the gateway auto-detects the dashboard from its image path.
- **No hardware passthrough by default.** GPIO / USB need explicit `--device` flags (`--device /dev/ttyUSB0`), and the container user needs matching GID for `dialout`/`gpio` groups.

## Next

- [Service management](./service.md)
- [Operations → Network deployment](../ops/network-deployment.md): tunnels, reverse proxies
