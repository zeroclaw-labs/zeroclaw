// Populate the sidebar
//
// This is a script, and not included directly in the page, to control the total size of the book.
// The TOC contains an entry for each page, so if each page includes a copy of the TOC,
// the total size of the page becomes O(n**2).
class MDBookSidebarScrollbox extends HTMLElement {
    constructor() {
        super();
    }
    connectedCallback() {
        this.innerHTML = '<ol class="chapter"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="introduction.html"><strong aria-hidden="true">1.</strong> Introducción</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/index.html"><strong aria-hidden="true">2.</strong> Filosofía</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/you-own-it.html"><strong aria-hidden="true">2.1.</strong> Eres el propietario</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/security-first.html"><strong aria-hidden="true">2.2.</strong> Seguridad primero, con vías de escape</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/minimal.html"><strong aria-hidden="true">2.3.</strong> Mínimo: en tamaño de binario, dependencias y superficie de exposición</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/provider-agnostic.html"><strong aria-hidden="true">2.4.</strong> Independiente del proveedor</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/what-this-isnt.html"><strong aria-hidden="true">2.5.</strong> Lo que esto no es</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="philosophy/how-decisions-get-made.html"><strong aria-hidden="true">2.6.</strong> Cómo se toman las decisiones</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/index.html"><strong aria-hidden="true">3.</strong> Primeros pasos</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/concepts.html"><strong aria-hidden="true">3.1.</strong> Conceptos</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/quickstart.html"><strong aria-hidden="true">3.2.</strong> Inicio rápido</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/switch-from-hermes.html"><strong aria-hidden="true">3.3.</strong> Cambiar desde Hermes Agent</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/yolo.html"><strong aria-hidden="true">3.4.</strong> Modo YOLO</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/multi-model-setup.html"><strong aria-hidden="true">3.5.</strong> Configuración del modelo múltiple</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="getting-started/language.html"><strong aria-hidden="true">3.6.</strong> Idioma y traducciones</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/overview.html"><strong aria-hidden="true">4.</strong> zerocode</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/running.html"><strong aria-hidden="true">4.1.</strong> Ejecutando zerocode</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/config.html"><strong aria-hidden="true">4.2.</strong> Panel de configuración</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/themes.html"><strong aria-hidden="true">4.3.</strong> Temas y colores del terminal</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/remote.html"><strong aria-hidden="true">4.4.</strong> Configuración remota (WSS)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/secure-transport.html"><strong aria-hidden="true">4.5.</strong> Transporte seguro (configuración de extremo a extremo)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="zerocode/environment.html"><strong aria-hidden="true">4.6.</strong> Transferencia directa del entorno</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/index.html"><strong aria-hidden="true">5.</strong> Instalación</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/linux.html"><strong aria-hidden="true">5.1.</strong> Linux</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/macos.html"><strong aria-hidden="true">5.2.</strong> macOS</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/windows.html"><strong aria-hidden="true">5.3.</strong> Windows</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/freebsd.html"><strong aria-hidden="true">5.4.</strong> FreeBSD</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/nixos.html"><strong aria-hidden="true">5.5.</strong> NixOS</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/container.html"><strong aria-hidden="true">5.6.</strong> Docker y contenedores</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/service.html"><strong aria-hidden="true">5.7.</strong> Gestión de servicios</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="setup/dist-files.html"><strong aria-hidden="true">5.8.</strong> Archivos de instalación de la plataforma</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/overview.html"><strong aria-hidden="true">6.</strong> Arquitectura</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/request-lifecycle.html"><strong aria-hidden="true">6.1.</strong> Ciclo de vida de la solicitud</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/channel-runtime-lifecycle.html"><strong aria-hidden="true">6.2.</strong> Ciclo de vida del runtime del canal</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/tool-execution-lifecycle.html"><strong aria-hidden="true">6.3.</strong> Ciclo de vida de ejecución de herramientas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/background-work-lifecycle.html"><strong aria-hidden="true">6.4.</strong> Ciclo de vida del trabajo en segundo plano</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/provider-routing-lifecycle.html"><strong aria-hidden="true">6.5.</strong> Ciclo de vida del enrutamiento del proveedor</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/provider-capabilities.html"><strong aria-hidden="true">6.6.</strong> Propiedad de las capacidades del proveedor</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/response-parsing.html"><strong aria-hidden="true">6.7.</strong> Análisis de la respuesta</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/chat-call-inputs.html"><strong aria-hidden="true">6.8.</strong> Entradas de llamadas al chat</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/crates.html"><strong aria-hidden="true">6.9.</strong> Cajas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/index.html"><strong aria-hidden="true">6.10.</strong> Registros de decisiones de arquitectura</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-001-rust-first.html"><strong aria-hidden="true">6.10.1.</strong> ADR-001: Rust primero</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-002-trait-driven-extensibility.html"><strong aria-hidden="true">6.10.2.</strong> ADR-002: Extensibilidad impulsada por traits</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-003-wasm-plugin-model.html"><strong aria-hidden="true">6.10.3.</strong> ADR-003: bootstrap del plugin de Extism</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-004-tool-shared-state-ownership.html"><strong aria-hidden="true">6.10.4.</strong> ADR-004: Propiedad del estado compartido de la herramienta</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-005-pluggable-memory-backends.html"><strong aria-hidden="true">6.10.5.</strong> ADR-005: Backends de memoria conectables</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-006-runtime-channel-plugins.html"><strong aria-hidden="true">6.10.6.</strong> ADR-006: Complementos de canal en tiempo de ejecución</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-007-gateway-extraction.html"><strong aria-hidden="true">6.10.7.</strong> ADR-007: Extracción de la puerta de enlace</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-008-goal-mode-control-plane-and-usage-accounting.html"><strong aria-hidden="true">6.10.8.</strong> ADR-008: Plano de control del modo objetivo</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-009-wit-wasmtime-plugin-execution.html"><strong aria-hidden="true">6.10.9.</strong> ADR-009: ejecución del complemento WIT/wasmtime</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-010-memory-authority-boundaries.html"><strong aria-hidden="true">6.10.10.</strong> ADR-010: Límites de autoridad de memoria</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-011-multi-agent-runtime-boundaries.html"><strong aria-hidden="true">6.10.11.</strong> ADR-011: Límites del entorno de ejecución multiagente</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-012-generation-scoped-live-config-apply.html"><strong aria-hidden="true">6.10.12.</strong> ADR-012: Aplicación de configuración en vivo con alcance de generación</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-013-key-source-authority.html"><strong aria-hidden="true">6.10.13.</strong> ADR-013: Autoridad de la fuente de claves</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-014-plugin-egress-authority.html"><strong aria-hidden="true">6.10.14.</strong> ADR-014: Autoridad de salida de plugins</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-015-unified-capability-catalog.html"><strong aria-hidden="true">6.10.15.</strong> ADR-015: Catálogo unificado de capacidades</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-016-holding-crate-exceptions.html"><strong aria-hidden="true">6.10.16.</strong> ADR-016: Excepciones del holding-crate</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-017-inbound-authentication-and-principals.html"><strong aria-hidden="true">6.10.17.</strong> ADR-017: Autenticación entrante y principales</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/decisions/ADR-018-runtime-security-and-provenance.html"><strong aria-hidden="true">6.10.18.</strong> ADR-018: Seguridad en tiempo de ejecución y procedencia</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/logging.html"><strong aria-hidden="true">6.11.</strong> Registro</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/runtime-state-and-persistence.html"><strong aria-hidden="true">6.12.</strong> Estado en tiempo de ejecución y persistencia</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/memory-payload-lifecycle.html"><strong aria-hidden="true">6.13.</strong> Ciclo de vida de la memoria y la carga útil</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/config-lifecycle.html"><strong aria-hidden="true">6.14.</strong> Ciclo de vida de la configuración</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/generated-documentation-pipeline.html"><strong aria-hidden="true">6.15.</strong> Canalización de documentación generada</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/localization-catalog-lifecycle.html"><strong aria-hidden="true">6.16.</strong> Ciclo de vida del catálogo de localización</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/rpc-socket.html"><strong aria-hidden="true">6.17.</strong> Transporte de sockets RPC</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="architecture/runtime-composition.html"><strong aria-hidden="true">6.18.</strong> Contrato de composición en tiempo de ejecución (propuesta)</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="reference/index.html"><strong aria-hidden="true">7.</strong> Referencia</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="reference/cli.html"><strong aria-hidden="true">7.1.</strong> CLI</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="reference/config.html"><strong aria-hidden="true">7.2.</strong> Config</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="reference/env-vars.html"><strong aria-hidden="true">7.3.</strong> Variables de entorno</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="reference/feature-matrix.html"><strong aria-hidden="true">7.4.</strong> Matriz de funciones: ZeroClaw vs OpenClaw vs Hermes Agent</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="api.html"><strong aria-hidden="true">7.5.</strong> API (rustdoc)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="gateway/api.html"><strong aria-hidden="true">7.6.</strong> API HTTP de Gateway</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="gateway/a2a-discovery.html"><strong aria-hidden="true">7.7.</strong> Descubrimiento de agentes A2A</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="gateway/web-dashboard.html"><strong aria-hidden="true">7.8.</strong> Panel web (web_dist_dir)</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/overview.html"><strong aria-hidden="true">8.</strong> Agentes</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/anatomy.html"><strong aria-hidden="true">8.1.</strong> Anatomía de un agente</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/filesystem.html"><strong aria-hidden="true">8.2.</strong> Componentes de Filesystem</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/operating.html"><strong aria-hidden="true">8.3.</strong> Ejecutar agentes</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/scheduled-jobs.html"><strong aria-hidden="true">8.4.</strong> Tareas programadas (cron)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/multi-agent-setup.html"><strong aria-hidden="true">8.5.</strong> Configuración multiagente</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/portability.html"><strong aria-hidden="true">8.6.</strong> Portabilidad de agentes</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/delegation.html"><strong aria-hidden="true">8.7.</strong> Delegación y SubAgentes</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/internals.html"><strong aria-hidden="true">8.8.</strong> Componentes internos del runtime</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/history-management.html"><strong aria-hidden="true">8.9.</strong> Gestión del historial</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="agents/session-prompts.html"><strong aria-hidden="true">8.10.</strong> Indicaciones de sesión persistentes</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/overview.html"><strong aria-hidden="true">9.</strong> Proveedores de modelos</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/catalog.html"><strong aria-hidden="true">9.1.</strong> Catálogo de proveedores</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/transcription.html"><strong aria-hidden="true">9.2.</strong> Proveedores de conversión de voz a texto</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/configuration.html"><strong aria-hidden="true">9.3.</strong> Configuración</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/streaming.html"><strong aria-hidden="true">9.4.</strong> Transmisión</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/routing.html"><strong aria-hidden="true">9.5.</strong> Enrutamiento</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/custom.html"><strong aria-hidden="true">9.6.</strong> Proveedores personalizados</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="providers/openai-codex-subscription.html"><strong aria-hidden="true">9.7.</strong> OpenAI Codex (suscripción)</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/overview.html"><strong aria-hidden="true">10.</strong> Canales e integraciones</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/peer-groups.html"><strong aria-hidden="true">10.1.</strong> Grupos de pares</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/matrix.html"><strong aria-hidden="true">10.2.</strong> Matrix</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/xmpp.html"><strong aria-hidden="true">10.3.</strong> XMPP / Prosody</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/telegram.html"><strong aria-hidden="true">10.4.</strong> Telegram</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/discord.html"><strong aria-hidden="true">10.5.</strong> Discord</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/slack.html"><strong aria-hidden="true">10.6.</strong> Slack</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/mattermost.html"><strong aria-hidden="true">10.7.</strong> Mattermost</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/msteams.html"><strong aria-hidden="true">10.8.</strong> Microsoft Teams</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/zulip.html"><strong aria-hidden="true">10.9.</strong> Zulip</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/line.html"><strong aria-hidden="true">10.10.</strong> LINE</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/nextcloud-talk.html"><strong aria-hidden="true">10.11.</strong> Nextcloud Talk</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/signal.html"><strong aria-hidden="true">10.12.</strong> Signal</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/whatsapp.html"><strong aria-hidden="true">10.13.</strong> WhatsApp</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/chat-others.html"><strong aria-hidden="true">10.14.</strong> Otras plataformas de chat</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/social.html"><strong aria-hidden="true">10.15.</strong> Social (Bluesky, Nostr, Twitter, Reddit)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/email.html"><strong aria-hidden="true">10.16.</strong> Correo electrónico</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/voice.html"><strong aria-hidden="true">10.17.</strong> Voz y telefonía</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/webhook.html"><strong aria-hidden="true">10.18.</strong> Webhooks</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/mqtt.html"><strong aria-hidden="true">10.19.</strong> MQTT</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/amqp.html"><strong aria-hidden="true">10.20.</strong> AMQP</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/filesystem.html"><strong aria-hidden="true">10.21.</strong> Filesystem</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="integrations/zega-ai.html"><strong aria-hidden="true">10.22.</strong> ZEGA AI (prototipo externo)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/git.html"><strong aria-hidden="true">10.23.</strong> Git (GitHub / Gitea / Forgejo)</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/git-github-app.html"><strong aria-hidden="true">10.23.1.</strong> Creando una GitHub App</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/git-gitea-forgejo.html"><strong aria-hidden="true">10.23.2.</strong> Creando un token de Gitea / Forgejo (Codeberg)</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="channels/acp.html"><strong aria-hidden="true">10.24.</strong> ACP (Protocolo de Cliente de Agente)</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/overview.html"><strong aria-hidden="true">11.</strong> Herramientas y extensibilidad</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/choosing-a-tool-set.html"><strong aria-hidden="true">11.1.</strong> Elegir un conjunto de herramientas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/mcp.html"><strong aria-hidden="true">11.2.</strong> MCP (Protocolo de Contexto del Modelo)</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/browser.html"><strong aria-hidden="true">11.3.</strong> Automatización del navegador</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/relationship-memory.html"><strong aria-hidden="true">11.4.</strong> Memoria de relación</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/relationship-memory-skill-template.html"><strong aria-hidden="true">11.4.1.</strong> Usando la memoria de relaciones de skills</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/skills.html"><strong aria-hidden="true">11.5.</strong> Habilidades</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/skill-bundles.html"><strong aria-hidden="true">11.5.1.</strong> Paquetes de habilidades</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="tools/python-skills.html"><strong aria-hidden="true">11.6.</strong> Habilidades de Python</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/overview.html"><strong aria-hidden="true">12.</strong> Seguridad y autonomía</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/model.html"><strong aria-hidden="true">12.1.</strong> El modelo de seguridad</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/authentication.html"><strong aria-hidden="true">12.2.</strong> Autenticación y principales</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/identity-providers.html"><strong aria-hidden="true">12.2.1.</strong> Proveedores de identidad</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/autonomy.html"><strong aria-hidden="true">12.3.</strong> Niveles de autonomía</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/sandboxing.html"><strong aria-hidden="true">12.4.</strong> Aislamiento</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="security/tool-receipts.html"><strong aria-hidden="true">12.5.</strong> Recibos de la herramienta</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/overview.html"><strong aria-hidden="true">13.</strong> Operaciones y despliegue</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/service.html"><strong aria-hidden="true">13.1.</strong> Servicio y demonio</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/observability.html"><strong aria-hidden="true">13.2.</strong> Registros y observabilidad</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/cost-tracking.html"><strong aria-hidden="true">13.3.</strong> Seguimiento de costos</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/troubleshooting.html"><strong aria-hidden="true">13.4.</strong> Solución de problemas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/network-deployment.html"><strong aria-hidden="true">13.5.</strong> Despliegue de red</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="ops/eval-harness.html"><strong aria-hidden="true">13.6.</strong> Arnés de evaluación</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/index.html"><strong aria-hidden="true">14.</strong> Hardware y placas</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/subsystem.html"><strong aria-hidden="true">14.1.</strong> Subsistema de hardware</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/adding-boards-and-tools.html"><strong aria-hidden="true">14.2.</strong> Agregar placas y herramientas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/hardware-peripherals-design.html"><strong aria-hidden="true">14.3.</strong> Diseño de periféricos</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/arduino-uno-q-setup.html"><strong aria-hidden="true">14.4.</strong> Arduino Uno Q</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/nucleo-setup.html"><strong aria-hidden="true">14.5.</strong> STM32 Nucleo</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/android-setup.html"><strong aria-hidden="true">14.6.</strong> Android</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="hardware/raspberry-pi-setup.html"><strong aria-hidden="true">14.7.</strong> Raspberry Pi</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/index.html"><strong aria-hidden="true">15.</strong> Procedimientos operativos estándar</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/how-it-works.html"><strong aria-hidden="true">15.1.</strong> Cómo se ejecutan los SOPs</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/syntax.html"><strong aria-hidden="true">15.2.</strong> Sintaxis</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/decision-models.html"><strong aria-hidden="true">15.3.</strong> Modelos de decisión</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/cookbook.html"><strong aria-hidden="true">15.4.</strong> Recetario</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/overview.html"><strong aria-hidden="true">15.5.</strong> SOP Fan-In</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/mqtt.html"><strong aria-hidden="true">15.5.1.</strong> MQTT</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/filesystem.html"><strong aria-hidden="true">15.5.2.</strong> Filesystem</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/amqp.html"><strong aria-hidden="true">15.5.3.</strong> AMQP</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/channel.html"><strong aria-hidden="true">15.5.4.</strong> Canal</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/git.html"><strong aria-hidden="true">15.5.5.</strong> Git</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/manual.html"><strong aria-hidden="true">15.5.6.</strong> Manual</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/webhook.html"><strong aria-hidden="true">15.5.7.</strong> Webhook</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/cron.html"><strong aria-hidden="true">15.5.8.</strong> Cron</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/peripheral.html"><strong aria-hidden="true">15.5.9.</strong> Periférico</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/fan-in/calendar.html"><strong aria-hidden="true">15.5.10.</strong> Calendario</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/observability.html"><strong aria-hidden="true">15.6.</strong> Observabilidad</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="sop/example.html"><strong aria-hidden="true">15.7.</strong> Ejemplo resuelto</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/index.html"><strong aria-hidden="true">16.</strong> Complementos</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/how-plugins-work.html"><strong aria-hidden="true">16.1.</strong> Cómo funcionan los complementos</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/tool-inventory.html"><strong aria-hidden="true">16.2.</strong> Inventario de herramientas integradas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/plugin-protocol.html"><strong aria-hidden="true">16.3.</strong> Protocolo de plugins</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/index.html"><strong aria-hidden="true">16.4.</strong> Guías</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/writing-a-tool-plugin.html"><strong aria-hidden="true">16.4.1.</strong> Escribiendo un complemento de herramienta</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/writing-a-channel-plugin.html"><strong aria-hidden="true">16.4.2.</strong> Escribir un complemento de canal</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/writing-a-memory-plugin.html"><strong aria-hidden="true">16.4.3.</strong> Escribir un plugin de memoria</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/distributing-plugins.html"><strong aria-hidden="true">16.4.4.</strong> Distribuir plugins</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="plugins/migrating-to-typed-config.html"><strong aria-hidden="true">16.4.5.</strong> Migración a la configuración tipada</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/building-docs.html"><strong aria-hidden="true">16.5.</strong> Compilar la documentación localmente</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="developing/web.html"><strong aria-hidden="true">16.6.</strong> Construyendo el panel web</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/index.html"><strong aria-hidden="true">17.</strong> Fundamentos (RFC)</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-001-intentional-architecture.html"><strong aria-hidden="true">17.1.</strong> Arquitectura intencional</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-002-documentation-standards.html"><strong aria-hidden="true">17.2.</strong> Estándares de documentación</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-003-governance.html"><strong aria-hidden="true">17.3.</strong> Gobernanza</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-004-engineering-infrastructure.html"><strong aria-hidden="true">17.4.</strong> Infraestructura de ingeniería</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-005-contribution-culture.html"><strong aria-hidden="true">17.5.</strong> Cultura de contribución</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="foundations/fnd-006-zero-compromise-in-practice.html"><strong aria-hidden="true">17.6.</strong> Cero compromisos en la práctica</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/index.html"><strong aria-hidden="true">18.</strong> Contribuir</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/how-to.html"><strong aria-hidden="true">18.1.</strong> Cómo contribuir</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/agent-guidelines.html"><strong aria-hidden="true">18.2.</strong> Directrices para agentes de programación</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/architecture-map.html"><strong aria-hidden="true">18.3.</strong> Arquitectura y mapa de contribución</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/rfcs.html"><strong aria-hidden="true">18.4.</strong> Proceso RFC</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/communication.html"><strong aria-hidden="true">18.5.</strong> Comunicación</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/privacy.html"><strong aria-hidden="true">18.6.</strong> Disciplina de privacidad y PII</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/testing.html"><strong aria-hidden="true">18.7.</strong> Pruebas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/user-boundary-proof.html"><strong aria-hidden="true">18.8.</strong> Prueba de límite de usuario</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/agent-policy-parity-harness.html"><strong aria-hidden="true">18.9.</strong> Paridad de políticas del agente</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/pr-review-protocol.html"><strong aria-hidden="true">18.10.</strong> Protocolo de revisión de PR</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="contributing/cla.html"><strong aria-hidden="true">18.11.</strong> Acuerdo de Licencia de Colaborador</a></span></li></ol><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/index.html"><strong aria-hidden="true">19.</strong> Mantenedores</a><a class="chapter-fold-toggle"><div>❱</div></a></span><ol class="section"><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/docs-and-translations.html"><strong aria-hidden="true">19.1.</strong> Documentación y traducciones</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/ci-and-actions.html"><strong aria-hidden="true">19.2.</strong> CI y Acciones</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/skills.html"><strong aria-hidden="true">19.3.</strong> Habilidades de agente del repositorio</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/pr-workflow.html"><strong aria-hidden="true">19.4.</strong> Flujo de trabajo de PR</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/reviewer-playbook.html"><strong aria-hidden="true">19.5.</strong> Manual del revisor</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/labels.html"><strong aria-hidden="true">19.6.</strong> Etiquetas</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/stability-tiers.html"><strong aria-hidden="true">19.7.</strong> Niveles de estabilidad</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/superseding.html"><strong aria-hidden="true">19.8.</strong> Reemplazando PRs</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/release-runbook.html"><strong aria-hidden="true">19.9.</strong> Manual de ejecución de la versión</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/release-verification.html"><strong aria-hidden="true">19.10.</strong> Verificación del artefacto de lanzamiento</a></span></li><li class="chapter-item "><span class="chapter-link-wrapper"><a href="maintainers/plugin-release-acceptance.html"><strong aria-hidden="true">19.11.</strong> Aceptación de la publicación del plugin</a></span></li></ol></li></ol>';
        // Set the current, active page, and reveal it if it's hidden
        let current_page = document.location.href.toString().split('#')[0].split('?')[0];
        if (current_page.endsWith('/')) {
            current_page += 'index.html';
        }
        const links = Array.prototype.slice.call(this.querySelectorAll('a'));
        const l = links.length;
        for (let i = 0; i < l; ++i) {
            const link = links[i];
            const href = link.getAttribute('href');
            if (href && !href.startsWith('#') && !/^(?:[a-z+]+:)?\/\//.test(href)) {
                link.href = path_to_root + href;
            }
            // The 'index' page is supposed to alias the first chapter in the book.
            // Check both with and without the '.html' suffix to be robust against pretty URLs
            if (link.href.replace(/\.html$/, '') === current_page.replace(/\.html$/, '')
                || i === 0
                && path_to_root === ''
                && current_page.endsWith('/index.html')) {
                link.classList.add('active');
                let parent = link.parentElement;
                while (parent) {
                    if (parent.tagName === 'LI' && parent.classList.contains('chapter-item')) {
                        parent.classList.add('expanded');
                    }
                    parent = parent.parentElement;
                }
            }
        }
        // Track and set sidebar scroll position
        this.addEventListener('click', e => {
            if (e.target.tagName === 'A') {
                const clientRect = e.target.getBoundingClientRect();
                const sidebarRect = this.getBoundingClientRect();
                sessionStorage.setItem('sidebar-scroll-offset', clientRect.top - sidebarRect.top);
            }
        }, { passive: true });
        const sidebarScrollOffset = sessionStorage.getItem('sidebar-scroll-offset');
        sessionStorage.removeItem('sidebar-scroll-offset');
        if (sidebarScrollOffset !== null) {
            // preserve sidebar scroll position when navigating via links within sidebar
            const activeSection = this.querySelector('.active');
            if (activeSection) {
                const clientRect = activeSection.getBoundingClientRect();
                const sidebarRect = this.getBoundingClientRect();
                const currentOffset = clientRect.top - sidebarRect.top;
                this.scrollTop += currentOffset - parseFloat(sidebarScrollOffset);
            }
        } else {
            // scroll sidebar to current active section when navigating via
            // 'next/previous chapter' buttons
            const activeSection = document.querySelector('#mdbook-sidebar .active');
            if (activeSection) {
                activeSection.scrollIntoView({ block: 'center' });
            }
        }
        // Toggle buttons
        const sidebarAnchorToggles = document.querySelectorAll('.chapter-fold-toggle');
        function toggleSection(ev) {
            ev.currentTarget.parentElement.parentElement.classList.toggle('expanded');
        }
        Array.from(sidebarAnchorToggles).forEach(el => {
            el.addEventListener('click', toggleSection);
        });
    }
}
window.customElements.define('mdbook-sidebar-scrollbox', MDBookSidebarScrollbox);


// ---------------------------------------------------------------------------
// Support for dynamically adding headers to the sidebar.

(function() {
    // This is used to detect which direction the page has scrolled since the
    // last scroll event.
    let lastKnownScrollPosition = 0;
    // This is the threshold in px from the top of the screen where it will
    // consider a header the "current" header when scrolling down.
    const defaultDownThreshold = 150;
    // Same as defaultDownThreshold, except when scrolling up.
    const defaultUpThreshold = 300;
    // The threshold is a virtual horizontal line on the screen where it
    // considers the "current" header to be above the line. The threshold is
    // modified dynamically to handle headers that are near the bottom of the
    // screen, and to slightly offset the behavior when scrolling up vs down.
    let threshold = defaultDownThreshold;
    // This is used to disable updates while scrolling. This is needed when
    // clicking the header in the sidebar, which triggers a scroll event. It
    // is somewhat finicky to detect when the scroll has finished, so this
    // uses a relatively dumb system of disabling scroll updates for a short
    // time after the click.
    let disableScroll = false;
    // Array of header elements on the page.
    let headers;
    // Array of li elements that are initially collapsed headers in the sidebar.
    // I'm not sure why eslint seems to have a false positive here.
    // eslint-disable-next-line prefer-const
    let headerToggles = [];
    // This is a debugging tool for the threshold which you can enable in the console.
    let thresholdDebug = false;

    // Updates the threshold based on the scroll position.
    function updateThreshold() {
        const scrollTop = window.pageYOffset || document.documentElement.scrollTop;
        const windowHeight = window.innerHeight;
        const documentHeight = document.documentElement.scrollHeight;

        // The number of pixels below the viewport, at most documentHeight.
        // This is used to push the threshold down to the bottom of the page
        // as the user scrolls towards the bottom.
        const pixelsBelow = Math.max(0, documentHeight - (scrollTop + windowHeight));
        // The number of pixels above the viewport, at least defaultDownThreshold.
        // Similar to pixelsBelow, this is used to push the threshold back towards
        // the top when reaching the top of the page.
        const pixelsAbove = Math.max(0, defaultDownThreshold - scrollTop);
        // How much the threshold should be offset once it gets close to the
        // bottom of the page.
        const bottomAdd = Math.max(0, windowHeight - pixelsBelow - defaultDownThreshold);
        let adjustedBottomAdd = bottomAdd;

        // Adjusts bottomAdd for a small document. The calculation above
        // assumes the document is at least twice the windowheight in size. If
        // it is less than that, then bottomAdd needs to be shrunk
        // proportional to the difference in size.
        if (documentHeight < windowHeight * 2) {
            const maxPixelsBelow = documentHeight - windowHeight;
            const t = 1 - pixelsBelow / Math.max(1, maxPixelsBelow);
            const clamp = Math.max(0, Math.min(1, t));
            adjustedBottomAdd *= clamp;
        }

        let scrollingDown = true;
        if (scrollTop < lastKnownScrollPosition) {
            scrollingDown = false;
        }

        if (scrollingDown) {
            // When scrolling down, move the threshold up towards the default
            // downwards threshold position. If near the bottom of the page,
            // adjustedBottomAdd will offset the threshold towards the bottom
            // of the page.
            const amountScrolledDown = scrollTop - lastKnownScrollPosition;
            const adjustedDefault = defaultDownThreshold + adjustedBottomAdd;
            threshold = Math.max(adjustedDefault, threshold - amountScrolledDown);
        } else {
            // When scrolling up, move the threshold down towards the default
            // upwards threshold position. If near the bottom of the page,
            // quickly transition the threshold back up where it normally
            // belongs.
            const amountScrolledUp = lastKnownScrollPosition - scrollTop;
            const adjustedDefault = defaultUpThreshold - pixelsAbove
                + Math.max(0, adjustedBottomAdd - defaultDownThreshold);
            threshold = Math.min(adjustedDefault, threshold + amountScrolledUp);
        }

        if (documentHeight <= windowHeight) {
            threshold = 0;
        }

        if (thresholdDebug) {
            const id = 'mdbook-threshold-debug-data';
            let data = document.getElementById(id);
            if (data === null) {
                data = document.createElement('div');
                data.id = id;
                data.style.cssText = `
                    position: fixed;
                    top: 50px;
                    right: 10px;
                    background-color: 0xeeeeee;
                    z-index: 9999;
                    pointer-events: none;
                `;
                document.body.appendChild(data);
            }
            data.innerHTML = `
                <table>
                  <tr><td>documentHeight</td><td>${documentHeight.toFixed(1)}</td></tr>
                  <tr><td>windowHeight</td><td>${windowHeight.toFixed(1)}</td></tr>
                  <tr><td>scrollTop</td><td>${scrollTop.toFixed(1)}</td></tr>
                  <tr><td>pixelsAbove</td><td>${pixelsAbove.toFixed(1)}</td></tr>
                  <tr><td>pixelsBelow</td><td>${pixelsBelow.toFixed(1)}</td></tr>
                  <tr><td>bottomAdd</td><td>${bottomAdd.toFixed(1)}</td></tr>
                  <tr><td>adjustedBottomAdd</td><td>${adjustedBottomAdd.toFixed(1)}</td></tr>
                  <tr><td>scrollingDown</td><td>${scrollingDown}</td></tr>
                  <tr><td>threshold</td><td>${threshold.toFixed(1)}</td></tr>
                </table>
            `;
            drawDebugLine();
        }

        lastKnownScrollPosition = scrollTop;
    }

    function drawDebugLine() {
        if (!document.body) {
            return;
        }
        const id = 'mdbook-threshold-debug-line';
        const existingLine = document.getElementById(id);
        if (existingLine) {
            existingLine.remove();
        }
        const line = document.createElement('div');
        line.id = id;
        line.style.cssText = `
            position: fixed;
            top: ${threshold}px;
            left: 0;
            width: 100vw;
            height: 2px;
            background-color: red;
            z-index: 9999;
            pointer-events: none;
        `;
        document.body.appendChild(line);
    }

    function mdbookEnableThresholdDebug() {
        thresholdDebug = true;
        updateThreshold();
        drawDebugLine();
    }

    window.mdbookEnableThresholdDebug = mdbookEnableThresholdDebug;

    // Updates which headers in the sidebar should be expanded. If the current
    // header is inside a collapsed group, then it, and all its parents should
    // be expanded.
    function updateHeaderExpanded(currentA) {
        // Add expanded to all header-item li ancestors.
        let current = currentA.parentElement;
        while (current) {
            if (current.tagName === 'LI' && current.classList.contains('header-item')) {
                current.classList.add('expanded');
            }
            current = current.parentElement;
        }
    }

    // Updates which header is marked as the "current" header in the sidebar.
    // This is done with a virtual Y threshold, where headers at or below
    // that line will be considered the current one.
    function updateCurrentHeader() {
        if (!headers || !headers.length) {
            return;
        }

        // Reset the classes, which will be rebuilt below.
        const els = document.getElementsByClassName('current-header');
        for (const el of els) {
            el.classList.remove('current-header');
        }
        for (const toggle of headerToggles) {
            toggle.classList.remove('expanded');
        }

        // Find the last header that is above the threshold.
        let lastHeader = null;
        for (const header of headers) {
            const rect = header.getBoundingClientRect();
            if (rect.top <= threshold) {
                lastHeader = header;
            } else {
                break;
            }
        }
        if (lastHeader === null) {
            lastHeader = headers[0];
            const rect = lastHeader.getBoundingClientRect();
            const windowHeight = window.innerHeight;
            if (rect.top >= windowHeight) {
                return;
            }
        }

        // Get the anchor in the summary.
        const href = '#' + lastHeader.id;
        const a = [...document.querySelectorAll('.header-in-summary')]
            .find(element => element.getAttribute('href') === href);
        if (!a) {
            return;
        }

        a.classList.add('current-header');

        updateHeaderExpanded(a);
    }

    // Updates which header is "current" based on the threshold line.
    function reloadCurrentHeader() {
        if (disableScroll) {
            return;
        }
        updateThreshold();
        updateCurrentHeader();
    }


    // When clicking on a header in the sidebar, this adjusts the threshold so
    // that it is located next to the header. This is so that header becomes
    // "current".
    function headerThresholdClick(event) {
        // See disableScroll description why this is done.
        disableScroll = true;
        setTimeout(() => {
            disableScroll = false;
        }, 100);
        // requestAnimationFrame is used to delay the update of the "current"
        // header until after the scroll is done, and the header is in the new
        // position.
        requestAnimationFrame(() => {
            requestAnimationFrame(() => {
                // Closest is needed because if it has child elements like <code>.
                const a = event.target.closest('a');
                const href = a.getAttribute('href');
                const targetId = href.substring(1);
                const targetElement = document.getElementById(targetId);
                if (targetElement) {
                    threshold = targetElement.getBoundingClientRect().bottom;
                    updateCurrentHeader();
                }
            });
        });
    }

    // Takes the nodes from the given head and copies them over to the
    // destination, along with some filtering.
    function filterHeader(source, dest) {
        const clone = source.cloneNode(true);
        clone.querySelectorAll('mark').forEach(mark => {
            mark.replaceWith(...mark.childNodes);
        });
        dest.append(...clone.childNodes);
    }

    // Scans page for headers and adds them to the sidebar.
    document.addEventListener('DOMContentLoaded', function() {
        const activeSection = document.querySelector('#mdbook-sidebar .active');
        if (activeSection === null) {
            return;
        }

        const main = document.getElementsByTagName('main')[0];
        headers = Array.from(main.querySelectorAll('h2, h3, h4, h5, h6'))
            .filter(h => h.id !== '' && h.children.length && h.children[0].tagName === 'A');

        if (headers.length === 0) {
            return;
        }

        // Build a tree of headers in the sidebar.

        const stack = [];

        const firstLevel = parseInt(headers[0].tagName.charAt(1));
        for (let i = 1; i < firstLevel; i++) {
            const ol = document.createElement('ol');
            ol.classList.add('section');
            if (stack.length > 0) {
                stack[stack.length - 1].ol.appendChild(ol);
            }
            stack.push({level: i + 1, ol: ol});
        }

        // The level where it will start folding deeply nested headers.
        const foldLevel = 3;

        for (let i = 0; i < headers.length; i++) {
            const header = headers[i];
            const level = parseInt(header.tagName.charAt(1));

            const currentLevel = stack[stack.length - 1].level;
            if (level > currentLevel) {
                // Begin nesting to this level.
                for (let nextLevel = currentLevel + 1; nextLevel <= level; nextLevel++) {
                    const ol = document.createElement('ol');
                    ol.classList.add('section');
                    const last = stack[stack.length - 1];
                    const lastChild = last.ol.lastChild;
                    // Handle the case where jumping more than one nesting
                    // level, which doesn't have a list item to place this new
                    // list inside of.
                    if (lastChild) {
                        lastChild.appendChild(ol);
                    } else {
                        last.ol.appendChild(ol);
                    }
                    stack.push({level: nextLevel, ol: ol});
                }
            } else if (level < currentLevel) {
                while (stack.length > 1 && stack[stack.length - 1].level > level) {
                    stack.pop();
                }
            }

            const li = document.createElement('li');
            li.classList.add('header-item');
            li.classList.add('expanded');
            if (level < foldLevel) {
                li.classList.add('expanded');
            }
            const span = document.createElement('span');
            span.classList.add('chapter-link-wrapper');
            const a = document.createElement('a');
            span.appendChild(a);
            a.href = '#' + header.id;
            a.classList.add('header-in-summary');
            filterHeader(header.children[0], a);
            a.addEventListener('click', headerThresholdClick);
            const nextHeader = headers[i + 1];
            if (nextHeader !== undefined) {
                const nextLevel = parseInt(nextHeader.tagName.charAt(1));
                if (nextLevel > level && level >= foldLevel) {
                    const toggle = document.createElement('a');
                    toggle.classList.add('chapter-fold-toggle');
                    toggle.classList.add('header-toggle');
                    toggle.addEventListener('click', () => {
                        li.classList.toggle('expanded');
                    });
                    const toggleDiv = document.createElement('div');
                    toggleDiv.textContent = '❱';
                    toggle.appendChild(toggleDiv);
                    span.appendChild(toggle);
                    headerToggles.push(li);
                }
            }
            li.appendChild(span);

            const currentParent = stack[stack.length - 1];
            currentParent.ol.appendChild(li);
        }

        const onThisPage = document.createElement('div');
        onThisPage.classList.add('on-this-page');
        onThisPage.append(stack[0].ol);
        const activeItemSpan = activeSection.parentElement;
        activeItemSpan.after(onThisPage);
    });

    document.addEventListener('DOMContentLoaded', reloadCurrentHeader);
    document.addEventListener('scroll', reloadCurrentHeader, { passive: true });
})();

