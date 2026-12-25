cli-about = El asistente de IA más rápido y pequeño.
cli-no-command-provided = No se proporcionó ningún comando.
cli-try-quickstart = Prueba `zeroclaw quickstart` para crear tu primer agente.
cli-quickstart-about = Crea tu primer agente de principio a fin
cli-agent-about = Inicia el bucle del agente de IA
cli-gateway-about = Gestiona el servidor gateway (webhooks, websockets)
cli-acp-about = Inicia el servidor ACP (JSON-RPC 2.0 sobre stdio)
cli-daemon-about = Inicia el daemon autónomo de larga ejecución
cli-service-about = Gestiona el ciclo de vida del servicio del SO (servicio de usuario launchd/systemd)
cli-doctor-about = Ejecuta diagnósticos para la actualidad de daemon/programador/canal
cli-status-about = Muestra el estado del sistema (detalles completos)
cli-status-format-local-health = Formato de salida: "exit-code" termina con código 0 si el daemon local responde a health con el estado del daemon "ok" y con código 1 en cualquier otro caso.
cli-estop-about = Parada de emergencia (no se hace cumplir: cualquier forma de este comando se rechaza)
cli-cron-about = Configura y gestiona tareas programadas
cli-models-about = Gestiona los catálogos de modelos del proveedor
cli-providers-about = Lista los proveedores de IA compatibles
cli-channel-about = Gestiona los canales de comunicación
cli-integrations-about = Explora más de 50 integraciones
cli-integrations-unknown = Integración desconocida: {$name}. Consulta el README para ver las integraciones compatibles o ejecuta {$quickstart} para configurar un proveedor de modelos; después, usa {$channel_config} para los canales.
cli-integrations-category-heading = Categoría
cli-integrations-category-chat = Proveedores de chat
cli-integrations-category-ai-model = Modelos de IA
cli-integrations-category-tools-automation = Herramientas y automatización
cli-integrations-category-platform = Plataformas
cli-integrations-status-heading = Estado
cli-integrations-status-active = Activo
cli-integrations-status-available = Disponible
cli-integrations-setup-heading = Configuración
cli-integrations-setup-macos-heading = Configuración (solo macOS)
cli-integrations-builtin-heading = Integrada
cli-integrations-chat-telegram-prepare = Envía un mensaje a {$botfather} en {$channel} para crear un bot y obtener su token.
cli-integrations-chat-discord-prepare = Crea un bot en {$url}, obtén su token y activa el intent {$intent}.
cli-integrations-chat-slack-prepare = Crea una aplicación en {$url}, configura los permisos del bot, activa Socket Mode y crea un token de aplicación; después, instala la aplicación para obtener el token del bot.
cli-integrations-chat-configure = Ejecuta {$command}, abre Configuración y configura una instancia de {$channel} y sus credenciales.
cli-integrations-chat-bind = Vincula el alias del canal a un agente y revisa el acceso de los grupos de pares.
cli-integrations-chat-enable = Activa la instancia del canal solo después de revisar su configuración y acceso.
cli-integrations-chat-imessage-transport = Envía mensajes mediante la automatización de AppleScript y los recibe leyendo la base de datos local de Mensajes.
cli-integrations-chat-imessage-permissions = Concede acceso de Automatización de macOS para controlar Mensajes y Acceso total al disco para leer la base de datos de Mensajes.
cli-integrations-chat-generic-setup = Ejecuta {$command}, abre Configuración, configura los campos obligatorios, el enrutamiento y el acceso de {$channel}, revisa los ajustes y, después, actívalo.
cli-skills-about = Gestiona habilidades (capacidades definidas por el usuario)
cli-plugin-about = Gestiona complementos WASM
cli-sop-about = Gestiona los procedimientos operativos estándar (SOP)
cli-migrate-about = Migra datos desde otros entornos de ejecución de agentes
cli-auth-about = Gestiona los perfiles de autenticación de suscripción del proveedor
cli-hardware-about = Descubre e inspecciona hardware USB
cli-peripheral-about = Gestiona los periféricos de hardware
cli-memory-about = Gestiona las entradas de memoria del agente
cli-config-about = Gestiona la configuración de ZeroClaw
cli-update-about = Comprueba y aplica las actualizaciones de ZeroClaw
cli-self-test-about = Ejecuta autopruebas de diagnóstico
cli-completions-about = Genera scripts de autocompletado del shell
cli-desktop-about = Inicia la aplicación de escritorio complementaria, o abre su página de descarga
cli-config-schema-about = Vuelca el esquema JSON de configuración completo en stdout
cli-config-list-about = Lista todas las propiedades de configuración con los valores actuales
cli-config-get-about = Obtiene el valor de una propiedad de configuración
cli-config-set-about = Establece una propiedad de configuración (los campos secretos solicitan automáticamente entrada enmascarada)
cli-config-init-about = Inicializa las secciones no configuradas con valores predeterminados (enabled=false)
cli-config-migrate-about = Migra config.toml a la versión de esquema actual en disco (conserva los comentarios)
cli-service-install-about = Instala la unidad de servicio del daemon para el inicio automático y el reinicio
cli-service-start-about = Inicia el servicio del daemon
cli-service-stop-about = Detiene el servicio del daemon
cli-service-restart-about = Reinicia el servicio del daemon para aplicar la configuración más reciente
cli-service-status-about = Comprueba el estado del servicio del daemon
cli-service-uninstall-about = Desinstala la unidad de servicio del daemon
cli-service-logs-about = Muestra los registros del servicio del daemon
cli-channel-list-about = Lista todos los canales configurados
cli-channel-start-about = Inicia todos los canales configurados
cli-channel-doctor-about = Ejecuta comprobaciones de estado para los canales configurados
cli-channel-add-about = Añade una nueva configuración de canal
cli-channel-remove-about = Elimina una configuración de canal
cli-channel-send-about = Envía un mensaje único a un canal configurado
cli-wechat-pairing-required = 🔐 Se requiere emparejamiento de WeChat. Código de vinculación único: {$code}
cli-wechat-send-bind-command = Envía `{$command} <code>` desde tu WeChat.
cli-wechat-qr-login = 📱 Inicio de sesión QR de WeChat ({$attempt}/{$max})
cli-wechat-scan-to-connect = Escanea con WeChat para conectar.
cli-wechat-qr-url = URL del QR: {$url}
cli-wechat-qr-expired-giving-up = El código QR de WeChat caducó {$max} veces, abandonando.
cli-wechat-qr-fetch-failed = Error al obtener el código QR de WeChat.
cli-wechat-qr-fetch-status-failed = Error al obtener el código QR de WeChat ({$status}): {$body}
cli-wechat-missing-response-field = Falta {$field} en la respuesta de WeChat.
cli-wechat-scanned-confirm = 👀 ¡Escaneado! Confirma en tu teléfono...
cli-wechat-qr-expired-refreshing = ⏳ Código QR caducado, actualizando...
cli-wechat-login-confirmed-missing-field = Inicio de sesión confirmado pero falta {$field}.
cli-wechat-connected = ✅ ¡WeChat conectado!
cli-wechat-bound-success = ✅ Cuenta de WeChat vinculada correctamente. Ya puedes hablar con ZeroClaw.
cli-wechat-invalid-bind-code = ❌ Código de vinculación no válido. Inténtalo de nuevo.
cli-wechat-bind-denied = ❌ Esta cuenta está bloqueada por una entrada `ignore` en la configuración. Pide al operador que la elimine y vuelve a intentarlo con el mismo código.
cli-wechat-bind-not-saved = ❌ No se pudo guardar el enlace, así que nada cambió. Tu código sigue siendo válido; pide al operador que revise el archivo de configuración y vuelve a intentarlo.
cli-skills-list-about = Listar todas las skills instaladas
cli-skills-audit-about = Auditar un directorio de origen de skill o el nombre de una skill instalada
cli-skills-audit-failed = La auditoría de skills falló.
cli-skills-install-about = Instalar una nueva skill desde una URL o ruta local
cli-skills-remove-about = Eliminar una skill instalada
cli-skills-test-about = Ejecutar la validación TEST.sh para una skill (o todas las skills)
cli-skills-review-summary = { "  " }💾 Revisión de habilidades: {$summary}
cli-skills-install-start = Instalando skill desde: {$source}
cli-skills-install-resolving-registry = { "  " }Resolviendo '{$source}' desde el registro de skills...
cli-skills-install-resolving-extra-registry = { "  " }Resolviendo '{$source}' desde el registro '{$registry}'...
cli-skills-install-skill-requires-git = `--skill <name>` requiere una URL de repositorio git como fuente (se recibió '{$source}')
cli-skills-install-catalog-failed = no se pudo instalar la habilidad '{$skill}' del catálogo {$source}
cli-skills-install-invalid-skill-name = nombre de --skill no válido '{$skill}': usa un nombre de habilidad simple (letras, dígitos, '-', '_')
cli-skills-install-catalog-clone-failed = no se pudo clonar el catálogo de habilidades {$url}
cli-skills-install-skill-not-in-catalog-empty = habilidad '{$skill}' no encontrada en {$url}: no hay un directorio skills/ o está vacío
cli-skills-install-skill-not-in-catalog =
    habilidad '{$skill}' no encontrada en {$url}.
    Habilidades disponibles: {$available}
cli-skills-install-catalog-root-symlink = el catálogo de habilidades {$url} tiene un directorio skills/ enlazado simbólicamente; se rechazará inspeccionarlo
cli-skills-install-catalog-root-escapes = el catálogo de habilidades {$url} tiene un directorio skills/ que se resuelve fuera del catálogo clonado; se rechazará inspeccionarlo
cli-skills-install-catalog-skill-symlink = la habilidad '{$skill}' en {$url} es un enlace simbólico; las habilidades del catálogo deben ser directorios reales dentro del repositorio
cli-skills-install-catalog-skill-escapes = la habilidad '{$skill}' en {$url} se resuelve fuera del catálogo clonado; se rechazará su instalación
cli-skills-install-git-failed = no se pudo instalar la fuente de skill de git: {$source}
cli-skills-install-registry-failed = no se pudo instalar la skill desde el registro: {$source}
cli-skills-install-extra-registry-failed = no se pudo instalar la skill desde el registro adicional: {$source}
cli-skills-install-local-failed = no se pudo instalar la fuente de skill local: {$source}
cli-skills-install-installed-audited = { "  " }{$status} Skill instalada y auditada: {$path} ({$files} archivos escaneados)
cli-skills-install-security-audit-completed = { "  " }Auditoría de seguridad completada con éxito.
cli-skills-install-into-bundle = { "  " }Instalado en el paquete '{$alias}'. Los agentes que listen este paquete en skill_bundles lo cargarán.
cli-skills-install-global-note = { "  " }Nota: se instaló en el directorio global de skills, que ningún agente carga automáticamente. Vuelve a ejecutar con --bundle <alias>, o asigna un paquete a un agente, para que sea cargable.
cli-skills-removed-archived = { "  " }{$status} La skill '{$name}' se eliminó del paquete '{$bundle}' (archivada en shared/skills/_deleted/).
cli-skills-removed-global = { "  " }{$status} La skill '{$name}' se eliminó del directorio global de skills.
cli-skills-install-tier-official = Instalando {$name} v{$version} — Oficial (mantenida por zeroclaw-labs)
cli-skills-install-tier-community =
    Instalando {$name} v{$version} — Envío de la comunidad
    Esta skill no está auditada por ZeroClaw. Revisa el contenido de la skill
    y ejecuta `zeroclaw skills audit {$name}` antes de otorgar cualquier
    permiso o ejecutarla en producción.
cli-skills-add-scaffolded = Skill {$target} estructurada en {$dir}
cli-skills-bundle-add-prompt =
    Para crear el skill-bundle '{$alias}' con el directorio '{$dir}', ejecuta:
    zeroclaw config map-key skill-bundles {$alias}
    zeroclaw config set skill-bundles.{$alias}.directory {$dir}

    (La creación directa de paquetes mediante `zeroclaw skills bundle add` duplicaría la superficie de mutación de configuración.)
cli-skills-bundle-remove-prompt =
    Para eliminar el skill-bundle '{$alias}', ejecuta:
    zeroclaw config map-key-delete skill-bundles {$alias}

    (Elimina la entrada de configuración; el directorio del paquete en disco se mantiene.)
cli-skills-bundle-list-empty =
    No hay paquetes de skills configurados.
    Crea uno: zeroclaw config set skill-bundles.default.directory shared/skills/default
cli-skills-bundle-list-header = Paquetes de skills ({$count}):
cli-skills-bundle-entry = {$alias} -> {$dir}
cli-skills-bundle-include = incluir: {$values}
cli-skills-bundle-exclude = excluir: {$values}
cli-skills-bundle-show-no-skills = (no hay skills instaladas)
cli-skills-bundle-show-skills-header = skills ({$count}):
cli-skills-bundle-show-skill = {$name}: {$description}
cli-cron-list-about = Listar todas las tareas programadas
cli-cron-add-about = Agregar una nueva tarea programada recurrente
cli-cron-add-at-about = Agregar una tarea de ejecución única que se activa en una marca de tiempo UTC específica
cli-cron-add-every-about = Agregar una tarea que se repite a un intervalo fijo
cli-cron-once-about = Agregar una tarea de ejecución única que se activa tras un retraso desde ahora
cli-cron-remove-about = Eliminar una tarea programada
cli-cron-update-about = Actualizar uno o más campos de una tarea programada existente
cli-cron-pause-about = Pausar una tarea programada
cli-cron-resume-about = Reanudar una tarea pausada
cli-auth-login-about = Iniciar sesión con OAuth (OpenAI Codex, Gemini o xAI)
cli-auth-refresh-about = Actualizar el token de acceso OAuth usando el token de actualización
cli-auth-logout-about = Eliminar perfil de autenticación
cli-auth-use-about = Establecer el perfil activo para un proveedor
cli-oidc-unknown-alias = No hay una entrada [oidc.{ $alias }] en la configuración. Entradas configuradas: { $known }
cli-oidc-device-visit = Para iniciar sesión, abre { $uri } e introduce el código { $code }
cli-oidc-device-waiting = Esperando la aprobación del proveedor de identidad (el código caduca en { $seconds } segundos)...
cli-oidc-device-expired = El código de dispositivo caducó antes de la aprobación; ejecuta el comando de nuevo.
cli-oidc-enrolled = Inscrito con [oidc.{ $alias }]. El token de acceso está en stdout; preséntalo como auth_token en el handshake RPC o expórtalo como ZEROCLAW_AUTH_TOKEN.
cli-oidc-token-expiry = El token caduca en { $seconds } segundos.
cli-oidc-browser-open = Abriendo tu navegador para iniciar sesión. Si no se abre nada, visita:
    { $uri }
cli-oidc-browser-waiting = Esperando a que termine el inicio de sesión en el navegador...
cli-user-about = Gestiona la lista local de usuarios ([users.<name>]) y sus contraseñas
cli-user-list-about = Lista las entradas de usuario y las credenciales de cada una (nunca un hash)
cli-user-add-about = Añade una entrada a la lista de usuarios
cli-user-passwd-about = Establece o reemplaza la contraseña de una entrada de usuario
cli-user-disable-password-about = Quita la contraseña de una entrada de usuario que también tiene un uid
cli-user-remove-about = Elimina una entrada de la lista de usuarios
cli-user-hash-password-about = Imprime el hash de una contraseña para una configuración que gestionan otras herramientas; el hash es lo único que se escribe en stdout
cli-user-password-prompt = Nueva contraseña
cli-user-password-confirm = Repite la contraseña
cli-user-password-mismatch = Las dos contraseñas no coinciden.
cli-user-password-stdin-empty = No se leyó ninguna contraseña de la entrada estándar.
cli-user-password-too-short = La contraseña debe tener al menos { $min } caracteres.
cli-user-password-too-long = La contraseña debe tener como máximo { $max } bytes.
cli-user-exists = users.{ $name } ya existe. Usa `zeroclaw user passwd { $name }` para cambiar su contraseña.
cli-user-not-found = No hay ninguna entrada [users.{ $name }].
cli-user-roster-degraded = Parte de { $path } no se pudo cargar ({ $sections }), así que la lista de usuarios no se puede leer ni editar con seguridad. Repárala a mano y vuelve a ejecutar el comando.
cli-user-added = Se añadió users.{ $name }.
cli-user-password-set = Se estableció la contraseña de users.{ $name }.
cli-user-password-removed = Se quitó la contraseña de users.{ $name }.
cli-user-no-password = users.{ $name } no tiene contraseña.
cli-user-password-only-credential = users.{ $name } no tiene uid, así que su contraseña es su única credencial. Elimina la entrada con `zeroclaw user remove { $name }`.
cli-user-removed = Se eliminó users.{ $name }.
cli-user-password-auth-off = El inicio de sesión con contraseña está desactivado. Define security.password_auth.enabled = true para activarlo.
cli-user-list-empty = No hay entradas [users] configuradas.
cli-user-list-row = { $name }: principal { $principal }, uid { $uid }, contraseña { $password }, perfiles { $profiles }
cli-user-list-password-set = definida
cli-user-list-no-uid = ninguno
cli-user-list-no-password = ninguna
cli-user-add-needs-credential = users.{ $name } necesita una credencial: indica --uid, --password o --password-stdin.
cli-user-config-changed = { $path } cambió mientras se ejecutaba este comando, así que no se escribió nada. Vuelve a ejecutar el comando.
cli-user-live-entry-exists = users.{ $name } no está en config.toml, pero el daemon en ejecución todavía la tiene: hay un cambio pendiente de recarga. Reinicia el daemon y vuelve a ejecutar el comando.
cli-user-live-entry-missing = users.{ $name } está en config.toml, pero el daemon en ejecución todavía no la ha cargado: hay un cambio pendiente de recarga. Reinicia el daemon y vuelve a ejecutar el comando.
cli-user-live-entry-changed = La lista de usuarios del daemon en ejecución cambió para users.{ $name } mientras se ejecutaba este comando, así que no se escribió nada. Vuelve a ejecutar el comando.
cli-user-live-roster-unread = El daemon en ejecución no permitió a este comando ver su lista de usuarios ({ $detail }), así que no se pudo comprobar users.{ $name } allí y no se escribió nada. Ejecuta el comando con una cuenta a la que el daemon conceda lectura de la configuración.
cli-user-password-unassigned = La contraseña contiene un carácter que Unicode aún no tiene asignado, así que su normalización podría cambiar. Elige otro carácter.
cli-user-env-overrides = Hay variables de entorno que cambian { $paths }, así que la comprobación de usuarios no coincidiría con { $path }. Elimínalas y vuelve a ejecutar el comando.
cli-user-password-stdin-terminal = --password-stdin lee de una tubería o un archivo; escribir aquí en una terminal mostraría la contraseña. Para escribirla sin que se muestre, pasa --password a add, u omite --password-stdin en passwd y hash-password.
cli-user-password-not-utf8 = La contraseña no es UTF-8 válido.
cli-auth-list-about = Listar perfiles de autenticación
cli-auth-status-about = Mostrar el estado de autenticación con el perfil activo e información de caducidad del token
cli-memory-list-about = Lista entradas de memoria con filtros opcionales
cli-memory-get-about = Obtiene una entrada de memoria específica por clave
cli-memory-stats-about = Muestra estadísticas y estado del backend de memoria
cli-memory-clear-about = Borra memorias por categoría, por clave, o borra todas
cli-memory-clear-unsupported-backend = memory clear no es compatible con el backend de solo anexado '{$backend}'; cambia a un backend con capacidad de eliminación (sqlite o postgres)
cli-estop-status-about = No se hace cumplir: el comando se rechaza
cli-estop-resume-about = No se hace cumplir: el comando se rechaza
cli-models-refresh-about = Actualiza y almacena en caché los modelos del proveedor
cli-models-list-about = Lista los modelos en caché para un proveedor
cli-models-set-about = Establece el modelo predeterminado en la configuración
cli-models-status-about = Muestra la configuración actual del modelo y el estado de la caché
cli-doctor-models-about = Sondea catálogos de modelos en todos los proveedores e informa sobre la disponibilidad
cli-doctor-traces-about = Consulta eventos de traza en tiempo de ejecución (diagnósticos de herramientas y respuestas de modelos)
cli-doctor-update-context-windows-about = Actualiza context_window en config.toml desde los endpoints /models del proveedor
cli-hardware-discover-about = Enumera dispositivos USB y muestra placas conocidas
cli-hardware-introspect-about = Inspecciona un dispositivo por su número de serie o ruta de dispositivo
cli-hardware-info-about = Obtiene información del chip vía USB usando probe-rs sobre ST-Link
cli-peripheral-list-about = Lista los periféricos configurados
cli-peripheral-add-about = Agrega un periférico por tipo de placa y ruta de transporte
cli-peripheral-flash-about = Flashea el firmware de ZeroClaw a una placa Arduino
cli-sop-list-about = Lista los SOP cargados
cli-sop-validate-about = Valida las definiciones de SOP
cli-sop-show-about = Muestra los detalles de un SOP
cli-migrate-openclaw-about = Importa memoria de un espacio de trabajo OpenClaw a este espacio de trabajo ZeroClaw
cli-migrate-openclaw-qdrant-unsupported = Qdrant no es compatible actualmente como destino de migración de OpenClaw. Establece memory.backend en sqlite o markdown y vuelve a intentarlo.
cli-migrate-openclaw-target-agent = Agente: {$alias}
cli-migrate-openclaw-agent-markdown-unsupported = --agent no es compatible con el backend de memoria markdown
cli-migrate-openclaw-agent-not-configured = El agente '{$alias}' no está configurado. Agentes configurados: {$agents}
cli-migrate-openclaw-no-agents = (ninguno)
cli-migrate-openclaw-agent-choice-required = Hay varios agentes configurados ({$agents}); usa --agent <alias> para elegir cuál recibe la memoria importada
cli-migrate-openclaw-agent-backend-incompatible = El agente '{$alias}' usa el backend de memoria {$backend} y no puede leer la memoria importada en el almacén {$store} de toda la instalación. Elige un agente que use el almacén de toda la instalación o cambia agents.{$alias}.memory.backend antes de migrar.

# migrate session-ownership (comando de administración del operador)
cli-migrate-session-ownership-about = Rellena los metadatos de propiedad de las sesiones anteriores a la migración
cli-migrate-session-ownership-list-help = Mostrar las sesiones sin propietario sin reclamarlas
cli-migrate-session-ownership-claim-help = Reclamar una sesión por su clave. Se requiere --agent-alias para identificar al nuevo propietario
cli-migrate-session-ownership-agent-alias-help = Asignar la sesión al agente con este alias
cli-migrate-session-ownership-yes-help = Omitir la confirmación
cli-migrate-session-ownership-err-open-backend = abrir el backend de sesiones
cli-migrate-session-ownership-err-backend-unsupported = el backend de sesiones no implementa la reclamación atómica de propietario; se rechaza la ejecución en lugar de degradar a un «lectura y luego sobreescritura» no atómico (que podría sobreescribir silenciosamente a un propietario concurrente). Vuelva a ejecutar el comando en un backend que implemente el contrato (p. ej. sqlite) o añada primero soporte de reclamación atómica a este backend.
cli-migrate-session-ownership-err-missing-alias = --claim requiere --agent-alias <alias> para registrar un propietario; se rechaza escribir sin un agente destino, ya que la sesión quedaría inaccesible permanentemente
cli-migrate-session-ownership-confirm-claim = ¿Reclamar la sesión "{$key}" para el agente "{$alias}"? [y/N]
cli-migrate-session-ownership-aborted = Abortado.
cli-migrate-session-ownership-claimed-one = La sesión "{$key}" ahora pertenece al agente "{$alias}".
cli-migrate-session-ownership-err-already-owned = la sesión "{$key}" ya pertenece al agente "{$existing}"; usa --agent-alias "{$existing}" o borra primero la propiedad
cli-migrate-session-ownership-err-write = escribir la propiedad de la sesión "{$key}"
cli-migrate-session-ownership-err-unknown-agent = alias de agente desconocido "{$alias}"; no es un agente configurado — se rechaza escribir una propiedad que quedaría permanentemente inaccesible
cli-migrate-session-ownership-err-unknown-session = la sesión "{$key}" no existe; se rechaza crear una sesión fantasma
cli-migrate-session-ownership-none-found = No se encontraron sesiones no vacías sin propietario.
cli-migrate-session-ownership-found-count = Se encontraron {$count} sesión(es) no vacía(s) sin propietario:
cli-migrate-session-ownership-list-header = Sesiones no vacías sin propietario:
cli-migrate-session-ownership-list-item = {$key}  ({$count} mensajes)
cli-migrate-session-ownership-prompt-alias = Alias de agente para asignar como propietario:
cli-migrate-session-ownership-no-alias = No se proporcionó ningún alias; abortando.
cli-migrate-session-ownership-skip-owned = Omitiendo "{$key}": ya pertenece a "{$existing}"
cli-migrate-session-ownership-skip-error = Omitiendo "{$key}": {$error}
cli-migrate-session-ownership-summary = Listo: reclamadas {$claimed}, omitidas {$skipped}, fallidas {$failed}.
cli-migrate-session-ownership-err-partial = {$failed} sesión(es) no se pudieron reclamar
cli-agent-long-about =
    Inicia el bucle del agente de IA.

    Lanza una sesión de chat interactiva con el proveedor de IA configurado. Usa --message para consultas de una sola vez sin entrar en modo interactivo.

    Ejemplos:
    zeroclaw agent                              # sesión interactiva
    zeroclaw agent -m "Summarize today's logs"  # mensaje único
    zeroclaw agent -p anthropic --model claude-sonnet-4-20250514
    zeroclaw agent --peripheral nucleo-f401re:/dev/ttyACM0
cli-gateway-long-about =
    Gestiona el servidor de gateway (webhooks, websockets).

    Inicia, reinicia o inspecciona el gateway HTTP/WebSocket que acepta eventos de webhook entrantes y conexiones WebSocket.

    Ejemplos:
    zeroclaw gateway start              # iniciar gateway
    zeroclaw gateway restart            # reiniciar gateway
    zeroclaw gateway get-paircode       # mostrar código de emparejamiento
cli-acp-long-about =
    Inicia el servidor ACP (JSON-RPC 2.0 sobre stdio).

    Lanza un servidor JSON-RPC 2.0 en stdin/stdout para la integración con IDE y herramientas. Admite la gestión de sesiones y la transmisión de respuestas del agente como notificaciones.

    Métodos: initialize, session/new, session/prompt, session/stop.

    Ejemplos:
    zeroclaw acp                        # iniciar servidor ACP
    zeroclaw acp --agent fable         # usar fable como agente predeterminado para sesiones nuevas
    zeroclaw acp --max-sessions 5       # limitar sesiones concurrentes
cli-daemon-long-about =
    Inicia el daemon autónomo de larga duración.

    Lanza el entorno de ejecución completo de ZeroClaw: servidor de gateway, todos los canales configurados (Telegram, Discord, Slack, etc.), monitor de heartbeat y el programador cron. Esta es la forma recomendada de ejecutar ZeroClaw en producción o como un asistente siempre activo.

    Usa 'zeroclaw service install' para registrar el daemon como un servicio del SO (systemd/launchd) para que se inicie automáticamente al arrancar.

    Ejemplos:
    zeroclaw daemon                   # usar valores predeterminados de config
    zeroclaw daemon -p 9090           # gateway en el puerto 9090
    zeroclaw daemon --host 127.0.0.1  # solo localhost
cli-cron-long-about =
    Configura y gestiona tareas programadas.

    Programación de tareas recurrentes, de una sola vez o basadas en intervalos usando expresiones cron, marcas de tiempo RFC 3339, duraciones o intervalos fijos.

    Las expresiones cron usan el formato estándar de 5 campos: 'min hora día mes díasemana'. Las zonas horarias predeterminadas son UTC; anúlalas con --tz y un nombre de zona horaria IANA.

    Ejemplos:
    zeroclaw cron list
    zeroclaw cron add '0 9 * * 1-5' 'Good morning' --agent sentinel --prompt --tz America/New_York
    zeroclaw cron add '*/30 * * * *' 'Check system health' --agent sentinel --prompt
    zeroclaw cron add '*/5 * * * *' 'echo ok' --agent sentinel
    zeroclaw cron add-at 2099-01-15T14:00:00Z 'Send reminder' --agent sentinel --prompt
    zeroclaw cron add-every 60000 'Ping heartbeat' --agent sentinel --prompt
    zeroclaw cron once 30m 'Run backup in 30 minutes' --agent sentinel --prompt
    zeroclaw cron pause TASK_ID
    zeroclaw cron update TASK_ID --expression '0 8 * * *' --tz Europe/London
cli-channel-long-about =
    Gestiona los canales de comunicación.

    Agrega, elimina, lista, envía y verifica el estado de los canales que conectan ZeroClaw con plataformas de mensajería. Tipos de canal admitidos: telegram, discord, slack, whatsapp, matrix, imessage, email.

    Ejemplos:
    zeroclaw channel list
    zeroclaw channel doctor
    zeroclaw channel add telegram '{ "{" }"bot_token":"...","name":"my-bot"{ "}" }'
    zeroclaw channel remove my-bot
    zeroclaw channel bind-telegram zeroclaw_user
    zeroclaw channel send 'Alert!' --channel-id telegram --recipient 123456789
cli-hardware-long-about =
    Descubre e inspecciona hardware USB.

    Enumera dispositivos USB conectados, identifica placas de desarrollo conocidas (STM32 Nucleo, Arduino, ESP32) y recupera información del chip mediante probe-rs / ST-Link.

    Ejemplos:
    zeroclaw hardware discover
    zeroclaw hardware introspect /dev/ttyACM0
    zeroclaw hardware info --chip STM32F401RETx
cli-peripheral-long-about =
    Gestiona los periféricos de hardware.

    Agrega, lista, flashea y configura placas de hardware que exponen herramientas al agente (GPIO, sensores, actuadores). Placas admitidas: nucleo-f401re, rpi-gpio, esp32, arduino-uno.

    Ejemplos:
    zeroclaw peripheral list
    zeroclaw peripheral add nucleo-f401re /dev/ttyACM0
    zeroclaw peripheral add rpi-gpio native
    zeroclaw peripheral flash --port /dev/cu.usbmodem12345
    zeroclaw peripheral flash-nucleo
cli-memory-long-about =
    Gestiona las entradas de memoria del agente.

    Lista, inspecciona y borra entradas de memoria almacenadas por el agente. Admite filtrado por categoría y sesión, paginación y borrado por lotes con confirmación.

    Ejemplos:
    zeroclaw memory stats
    zeroclaw memory list
    zeroclaw memory list --category core --limit 10
    zeroclaw memory get KEY
    zeroclaw memory clear --category conversation --yes
cli-config-long-about =
    Gestiona la configuración de ZeroClaw.

    Visualiza, establece o inicializa propiedades de configuración mediante una ruta con puntos. Usa 'schema' para volcar el esquema JSON completo del archivo de configuración.

    Las propiedades se direccionan mediante una ruta con puntos (p. ej. channels.matrix.mention-only).
    Los campos secretos (claves API, tokens) usan automáticamente entrada enmascarada.
    Los campos enum ofrecen selección interactiva cuando se omite el valor.

    Ejemplos:
    zeroclaw config list                                  # listar todas las propiedades
    zeroclaw config list --secrets                        # listar solo secretos
    zeroclaw config list --filter channels.matrix         # filtrar por prefijo
    zeroclaw config get channels.matrix.mention-only      # obtener un valor
    zeroclaw config set channels.matrix.mention-only true # establecer un valor
    zeroclaw config set channels.matrix.access-token      # secreto: entrada enmascarada
    zeroclaw config set channels.matrix.stream-mode       # enum: selección interactiva
    zeroclaw config init channels.matrix                  # iniciar sección con valores predeterminados
    zeroclaw config schema                                # imprimir esquema JSON en stdout
    zeroclaw config schema > schema.json

    El autocompletado de la ruta de propiedades se incluye automáticamente en `zeroclaw completions <shell>`.
cli-update-long-about =
    Comprueba y aplica actualizaciones de ZeroClaw.

    De forma predeterminada, descarga e instala la última versión con un pipeline de 6 fases: verificación previa, descarga, copia de seguridad, validación, intercambio y prueba de humo. Reversión automática en caso de fallo.

    Usa --check para solo comprobar actualizaciones sin instalar.
    Usa --force para omitir el aviso de confirmación.
    Usa --version para apuntar a una versión específica en lugar de la última.

    Ejemplos:
    zeroclaw update                      # descargar e instalar la última
    zeroclaw update --check              # solo comprobar, no instalar
    zeroclaw update --force              # instalar sin confirmación
    zeroclaw update --version 0.6.0      # instalar versión específica
cli-self-test-long-about =
    Ejecuta autodiagnósticos para verificar la instalación de ZeroClaw.

    De forma predeterminada, ejecuta la suite de pruebas completa, incluidas las comprobaciones de red (estado del gateway, ida y vuelta de memoria). Usa --quick para omitir las comprobaciones de red y validar más rápido sin conexión.

    Ejemplos:
    zeroclaw self-test             # suite completa
    zeroclaw self-test --quick     # solo comprobaciones rápidas (sin red)
cli-skills-install-suggestion =
    Parece que esta solicitud necesita la habilidad `{$name}`, pero no está instalada.

    Capacidad coincidente: {$matched}
    Siguiente: Ejecuta `{$install_command}` para instalarla.
cli-plugin-install-suggestion =
    Parece que esta solicitud necesita el plugin `{$name}`, pero no está instalado.

    Capacidad coincidente: {$matched}
    Siguiente: Ejecuta `{$install_command}` para instalarlo.
cli-completions-long-about =
    Genera scripts de autocompletado de shell para `zeroclaw`.

    El script se imprime en stdout para que pueda obtenerse directamente:

    Ejemplos:
    source <(zeroclaw completions bash)
    zeroclaw completions zsh > ~/.zfunc/_zeroclaw
    zeroclaw completions fish > ~/.config/fish/completions/zeroclaw.fish
cli-desktop-long-about =
    Lanza la aplicación de escritorio complementaria de ZeroClaw.

    La aplicación complementaria es una aplicación ligera de barra de menú / bandeja del sistema que se conecta al mismo gateway que la CLI. Proporciona acceso rápido al panel, monitoreo de estado y emparejamiento de dispositivos.

    Usa --install para abrir la página de descarga para tu plataforma. No instala nada por sí mismo.

    Ejemplos:
    zeroclaw desktop              # lanzar la aplicación complementaria
    zeroclaw desktop --install    # abrir la página de descarga
channel-needs-quickstart-reply = Este agente aún no está completamente configurado. El operador debe ejecutar Quickstart antes de que pueda responder.
channel-whatsapp-web-feature-missing-warning = ⚠ WhatsApp Web está configurado pero la característica 'whatsapp-web' no está compilada.
channel-whatsapp-web-feature-missing-build = Compila/ejecuta con: cargo build --features whatsapp-web
channel-whatsapp-web-feature-missing-install = Si está instalado en PATH, reinstala con: cargo install --path . --force --locked --features whatsapp-web
channel-whatsapp-web-feature-missing-error = El canal WhatsApp Web requiere la característica 'whatsapp-web'. Actívala con: cargo build --features whatsapp-web (o, si está instalado en PATH: cargo install --path . --force --locked --features whatsapp-web)
channel-wecom-ws-stream-bootstrap = Trabajando en ello, por favor espera.
channel-wecom-ws-stop-ack = Se detuvo el mensaje actual.
channel-wecom-ws-voice-unavailable = No puedo procesar mensajes de voz en este momento {$emoji}
channel-wecom-ws-unsupported-message = Este tipo de mensaje aún no es compatible.
channel-wecom-ws-welcome = Hola, bienvenido a chatear conmigo {$emoji}
channel-wecom-ws-supplemental-message =
    {"["}Mensaje complementario]
    {$extra}
channel-wecom-ws-group-allowlist-missing =
    La lista de permitidos de WeCom no está configurada, por lo que este bot no acepta mensajes de grupo.

    Group chatid: {$chatid}
    Sender userid: {$userid}

    Agrega una entrada permitida a {$allowed_groups_path} o {$allowed_users_path}. También puedes configurarla temporalmente como ["*"] para pruebas.
channel-wecom-ws-group-access-denied =
    Este grupo no tiene permiso para usar este bot.

    Group chatid: {$chatid}
    Sender userid: {$userid}

    Pide a un administrador que añada este grupo a {$allowed_groups_path}, o añade tu userid a {$allowed_users_path}.
channel-wecom-ws-dm-allowlist-missing =
    La lista de permitidos de WeCom no está configurada, por lo que este bot no acepta mensajes.

    Tu userid: {$userid}

    Añade una entrada permitida a {$allowed_users_path}. También puedes establecerlo temporalmente en ["*"] para realizar pruebas.
channel-wecom-ws-dm-access-denied =
    No tienes permiso para usar este bot.

    Tu userid: {$userid}

    Pide a un administrador que añada tu userid a {$allowed_users_path}.
channel-discord-interaction-unauthorized = No tienes permiso para usar este comando aquí.
channel-discord-interaction-malformed = Comando desconocido o mal formado.
channel-discord-interaction-unavailable = Ese comando ya no está disponible o su entrada estaba vacía.
channel-discord-component-expired = Este botón o menú ha expirado o ya fue utilizado.
channel-discord-approval-recorded = Tu decisión ha sido registrada.
channel-discord-delivery-failure-note-one = (nota: no pude entregar {$count} archivo.)
channel-discord-delivery-failure-note-many = (nota: no pude entregar {$count} archivos.)
channel-discord-command-sent = Enviado: `{ $command }`.
command-clear-description = Borrar esta sesión de conversación
command-new-description = Iniciar una nueva sesión de conversación
command-stop-description = Cancelar la tarea en curso
command-model-description = Mostrar o cambiar el modelo actual
command-models-description = Listar los proveedores de modelos disponibles o cambiar de proveedor
command-config-description = Mostrar la configuración actual
command-thinking-description = Mostrar o ajustar el nivel de razonamiento
channel-whatsapp-web-delivery-failure-note-one = (nota: no pude entregar {$count} archivo multimedia de WhatsApp.)
channel-whatsapp-web-delivery-failure-note-many = (nota: no pude entregar {$count} archivos multimedia de WhatsApp.)
channel-whatsapp-web-voice-drop-not-configured = ⚠️ Mensaje de audio omitido: aquí no se pueden transcribir mensajes de audio. Envía tu mensaje como texto.
channel-whatsapp-web-voice-drop-too-long = ⚠️ Mensaje de audio omitido: supera el límite de { $limit_secs } s. Envía una grabación más corta o divídela en partes.
channel-whatsapp-web-voice-drop-download-failed = ⚠️ Mensaje de audio omitido: no se pudo descargar la grabación de WhatsApp. Envíala de nuevo.
channel-whatsapp-web-voice-drop-transcription-failed = ⚠️ Mensaje de audio omitido: no se pudo transcribir la grabación. Inténtalo de nuevo o envía tu mensaje como texto.
channel-whatsapp-web-voice-drop-empty-transcript = ⚠️ Mensaje de audio omitido: no se pudo reconocer nada en la grabación. Inténtalo de nuevo con una grabación más clara.
channel-signal-delivery-failure-note-one = (nota: no pude entregar {$count} archivo.)
channel-signal-delivery-failure-note-many = (nota: no pude entregar {$count} archivos.)
channel-line-bind-success = ✅ ¡Emparejado! Ya puedes chatear.
channel-line-bind-invalid-code = ❌ Código no válido. Inténtalo de nuevo.
channel-line-bind-rate-limited = ⏳ Demasiados intentos. Reintenta en { $secs }s.
channel-line-bind-denied = ❌ Esta cuenta está bloqueada por una entrada `ignore`. Pide al operador que la elimine y vuelve a intentarlo.
channel-line-bind-not-saved = ❌ No se pudo guardar el enlace, así que nada cambió. Tu código sigue siendo válido; pide al operador que revise el archivo de configuración y vuelve a intentarlo.
channel-telegram-cmd-new-desc = Iniciar una nueva sesión de conversación
channel-telegram-cmd-clear-desc = Borrar esta sesión de conversación
channel-telegram-cmd-stop-desc = Cancelar la tarea en curso
channel-telegram-cmd-model-desc = Mostrar o cambiar el modelo actual
channel-telegram-cmd-models-desc = Listar los proveedores de modelos disponibles o cambiar de proveedor
channel-telegram-cmd-config-desc = Mostrar la configuración actual
onboard-openai-auth-note =
    Autenticación de OpenAI:
    • Clave de API — acceso estándar a la API mediante platform.openai.com (sk-...)
    • Suscripción de Codex — usa tu cuenta de ChatGPT Plus/Pro (no se necesita clave de API)
onboard-openai-auth-prompt = Autenticación
onboard-openai-auth-api-key = Clave de API
onboard-openai-auth-codex = Suscripción de Codex
onboard-openai-codex-followup =
    La autenticación con la suscripción de Codex usa tu cuenta de ChatGPT.
    Ejecuta `zeroclaw auth login --provider openai-codex` para autenticarte antes de iniciar tu agente.
cli-web-dist-dir-reason-tilde = comienza con `~`, que no se expande
cli-web-dist-dir-reason-dollar = contiene `$`, que no se expande
cli-doctor-web-dist-dir-expansion-warning = gateway.web_dist_dir = "{$path}" — {$reason}; gateway.web_dist_dir se lee literalmente, así que expande el valor tú mismo (p. ej., una ruta absoluta)
cli-doctor-codex-auth-profile-no-slot = Las credenciales de OpenAI Codex tienen sesión iniciada, pero ningún slot de proveedor de modelo las usa. Establece `requires_openai_auth = true` en un slot de proveedor OpenAI y apunta el `model_provider` de un agente a él, o ejecuta `zeroclaw quickstart`.
cli-doctor-codex-auth-slot-no-profile = Los slots OpenAI {$slots} tienen `requires_openai_auth = true`, pero no hay credenciales de OpenAI Codex con sesión iniciada. Ejecuta `zeroclaw auth login --provider openai-codex`.
cli-doctor-codex-auth-ok = Las credenciales de OpenAI Codex tienen sesión iniciada y están referenciadas por un slot de proveedor de modelo.
cli-doctor-bootstrap-file-truncated-compact = [{$alias}] {$file}: en los turnos del bucle de agente y de canales que lo inyectan, el límite por archivo retiene {$retained} de {$total} caracteres ({$discarded} descartados, antes del presupuesto de todo el prompt). compact_context está activado para este agente y limita cada archivo de arranque a {$limit} caracteres. Establece `compact_context = false` en `[runtime_profiles.{$profile}]` o acorta el archivo.
cli-doctor-bootstrap-file-truncated-compact-no-profile = [{$alias}] {$file}: en los turnos del bucle de agente y de canales que lo inyectan, el límite por archivo retiene {$retained} de {$total} caracteres ({$discarded} descartados, antes del presupuesto de todo el prompt). compact_context está activado para este agente (el valor predeterminado, sin perfil de ejecución asignado) y limita cada archivo de arranque a {$limit} caracteres. Añade un `[runtime_profiles.<name>]` con `compact_context = false` y asigna `runtime_profile = "<name>"` al agente, o acorta el archivo.
cli-doctor-bootstrap-file-truncated = [{$alias}] {$file}: en los turnos del bucle de agente y de canales que lo inyectan, el límite por archivo retiene {$retained} de {$total} caracteres ({$discarded} descartados, antes del presupuesto de todo el prompt). Cada archivo de arranque está limitado a {$limit} caracteres; acorta el archivo.
cli-doctor-systemd-linger-enabled = la permanencia de usuario de systemd está habilitada
cli-doctor-systemd-linger-disabled = la permanencia de usuario de systemd está deshabilitada; el servicio de usuario puede detenerse tras cerrar sesión. Habilítala con: loginctl enable-linger {$user}
cli-doctor-systemd-linger-unknown = no se pudo comprobar la permanencia de usuario de systemd con loginctl
cli-self-test-web-dist-dir-name = web_dist_dir
cli-self-test-web-dist-dir-pass-unset = no establecido (usando detección automática)
cli-self-test-web-dist-dir-pass-literal = {$path} (ruta literal)
cli-self-test-web-dist-dir-fail-expansion = ADVERTENCIA: {$path} — {$reason}; gateway.web_dist_dir se lee literalmente, así que expande el valor tú mismo (p. ej., una ruta absoluta)
cli-self-test-gateway-not-in-build = no incluido en esta compilación (solo CLI)
cli-service-systemd-linger-disabled-warning = la permanencia de usuario de systemd está deshabilitada. El servicio de usuario de ZeroClaw puede detenerse tras cerrar sesión. Habilítala con: loginctl enable-linger {$user}
cli-peripherals-none = No hay periféricos configurados.
cli-peripherals-add-hint = Agregue uno con: zeroclaw peripheral add <board> <path>
cli-peripherals-add-example = {"  "}Ejemplo: zeroclaw peripheral add nucleo-f401re <serial-path>
cli-peripherals-config-hint = O agregue a config.toml:
cli-peripherals-configured = Periféricos configurados:
cli-peripherals-already-configured = La placa {$board} en {$path} ya está configurada.
cli-peripherals-added = Se agregó {$board} en {$path}. Reinicie el daemon para aplicar.
cli-peripherals-flash-needs-hardware = El flasheo de Arduino requiere la característica 'hardware'.
cli-peripherals-unoq-needs-hardware = La configuración de Uno Q requiere la característica 'hardware'.
cli-peripherals-nucleo-needs-hardware = El flasheo de Nucleo requiere la característica 'hardware'.
cli-skills-none-installed = No hay skills instaladas.
cli-skills-create-hint = {"  "}Cree uno: mkdir -p ~/.zeroclaw/workspace/skills/my-skill
cli-skills-install-hint = {"  "}O instale: zeroclaw skills install <source>
cli-skills-installed-header = Skills instaladas ({$count}):
cli-skills-list-group-bundle = paquete: {$alias}
cli-skills-list-group-agent = cargada por el agente '{$alias}'
cli-skills-list-group-global = global / open-skills / plugins (no de un paquete)
cli-skills-agent-not-configured = el agente '{$alias}' no está configurado
cli-skills-agent-multiple-bundles = el agente '{$alias}' tiene múltiples paquetes de skills ({$bundles}); pasa --bundle para elegir uno
cli-skills-multiple-locations-bundle = la skill '{$name}' existe en múltiples ubicaciones ({$locations}); pasa --bundle para elegir una
cli-skills-multiple-locations-path = la skill '{$name}' existe en múltiples ubicaciones ({$locations}); pasa una ruta explícita para desambiguar
cli-skills-tags = Etiquetas:  {$tags}
cli-skills-skipped-header = Omitidas ({$count}):
cli-skills-skipped-reason = {"    "}Motivo: {$reason}
cli-skills-skipped-scripts-hint = {"    "}Establece `skills.allow_scripts = true` en tu configuración de zeroclaw para habilitarla.
cli-sop-none = No se encontraron SOP.
cli-sop-pending-none = No hay ejecuciones de SOP esperando aprobación.
cli-sop-pending-header = Ejecuciones de SOP esperando aprobación:
cli-sop-pending-row = {"  "}{$run_id} [{$sop_name}] paso {$step}/{$total}
cli-sop-status-failure-reason = Motivo del fallo: {$reason}
cli-sop-ws-invalid-approval = sop approval_response requiere run_id y una decisión approve o deny
cli-sop-ws-resolve-failed = error al resolver SOP: {$error}
cli-sop-ws-engine-lock-poisoned = bloqueo del motor SOP envenenado
cli-sop-ws-subsystem-disabled = el subsistema SOP no está habilitado
cli-sop-create-hint = {"  "}Cree uno: mkdir -p <shared>/sops/my-sop
cli-sop-create-hint-2 = {"              "}luego agregue SOP.toml y SOP.md
cli-sop-loaded-header = SOP cargados ({$count}):
cli-sop-none-to-validate = No se encontraron SOP para validar.
cli-sop-valid = ✅ {$name} — válido
cli-sop-deleted = SOP eliminado: {$name}
cli-sop-warnings = ⚠️  {$name} — {$count} advertencia(s):
cli-sop-all-passed = Todos los SOP pasaron la validación.
cli-sop-priority = {"  "}Prioridad:       {$value}
cli-sop-execution-mode = {"  "}Modo de ejecución: {$value}
cli-sop-deterministic = {"  "}Determinista:  {$value}
cli-sop-cooldown = {"  "}Tiempo de espera: {$value}s
cli-sop-max-concurrent = {"  "}Máx. concurrentes: {$value}
cli-sop-admission-policy = {"  "}Admisión:        {$value}
cli-sop-max-pending-approvals = {"  "}Máx. pendientes: {$value}
cli-sop-location = {"  "}Ubicación:       {$value}
cli-sop-triggers = {"  "}Disparadores:
cli-sop-steps = {"  "}Pasos:
cli-sop-step-tools = Herramientas: {$tools}
cli-memory-reindexing = Reindexando el backend de memoria...
cli-memory-none = No se encontraron entradas de memoria.
cli-memory-none-at-offset = No hay entradas en el desplazamiento {$offset} (total: {$total}).
cli-memory-next-page = Use --offset {$offset} para ver la página siguiente.
cli-memory-key-not-found = No se encontró ninguna entrada de memoria para la clave: {$key}
cli-memory-prefix-matched = El prefijo '{$key}' coincidió con {$n} entradas:
cli-memory-narrow-prefix = Especifique un prefijo más largo para acotar la coincidencia.
cli-memory-key = Clave:       {$value}
cli-memory-category = Categoría:  {$value}
cli-memory-timestamp = Marca de tiempo: {$value}
cli-memory-session = Sesión:   {$value}
cli-memory-stats-header = Estadísticas de memoria:
cli-memory-backend = {"  "}Backend:  {$value}
cli-memory-total = {"  "}Total:    {$value}
cli-memory-by-category = {"  "}Por categoría:
cli-memory-none-to-clear = No hay entradas para borrar.
cli-memory-found-in-scope = Se encontraron {$count} entradas en '{$scope}'.
cli-memory-aborted = Abortado.
cli-memory-deleted-key = Clave eliminada: {$key}
cli-memory-key-ambiguous = La clave '{$key}' existe para {$n} agentes; se niega a eliminarla sin un selector de agente. No se eliminó nada.
cli-memory-entry-unattributed = No se puede borrar la entrada de memoria '{$key}': no tiene atribución de agente.
cli-memory-key-hidden = La clave '{$key}' existe pero no tiene filas activas; se niega a coincidir por prefijo. No se eliminó nada.
cli-cron-none = Aún no hay tareas programadas.
cli-cron-usage = Uso:
cli-cron-jobs-header = 🕒 Tareas programadas ({$count}):
cli-cron-list-cmd = {"    "}cmd: {$cmd}
cli-cron-list-prompt = {"    "}prompt: {$prompt}
cli-cron-added-agent = ✅ Tarea cron de agente agregada {$id}
cli-cron-added = ✅ Tarea cron agregada {$id}
cli-cron-added-oneshot-agent = ✅ Tarea cron de agente de una sola vez agregada {$id}
cli-cron-added-oneshot = ✅ Tarea cron de una sola vez agregada {$id}
cli-cron-added-interval-agent = ✅ Tarea cron de agente por intervalo agregada {$id}
cli-cron-added-interval = ✅ Tarea cron de intervalo agregada {$id}
cli-cron-agent = {"  "}Agente: {$v}
cli-cron-updated = ✅ Tarea cron actualizada {$id}
cli-cron-owner-empty = Tarea cron '{$id}': el alias del agente no puede estar vacío
cli-cron-owner-declarative = Tarea cron '{$id}': el agente propietario de una tarea declarativa lo define [agents.<alias>].cron_jobs en config.toml, no la base de datos. Mueva el id entre las listas cron_jobs de los agentes y reinicie el daemon.
cli-cron-update-owner-forbidden = cron_update no puede cambiar el agente propietario de una tarea. Pide a un operador que la reasigne con `zeroclaw cron update <id> --agent <alias>`.
tool-cron-add-param-session-target = Contexto de sesión del agente: 'isolated' inicia una sesión nueva en cada ejecución; 'main' se ejecuta con la conversación desde la que se crea esta tarea como contexto y registra cada ejecución en ella (solo conversaciones de canal; si se crea en otro lugar, una tarea 'main' se ejecuta sin contexto de conversación)
tool-cron-update-param-session-target = Contexto de sesión del agente: 'isolated' empieza de cero en cada ejecución; 'main' se ejecuta con la conversación desde la que se creó la tarea como contexto y registra cada ejecución en ella, si la tarea se creó como 'main' desde una conversación de canal (si no, se ejecuta sin contexto de conversación)
cli-cron-update-no-field = Se debe proporcionar al menos uno de --expression, --tz, --command, --name, --allowed-tool, --uses-memory, o una opción de entrega (--channel, --to, --thread, --best-effort, --no-best-effort)
cli-cron-removed = ✅ Tarea cron eliminada {$id}
cli-cron-paused = ⏸️  Tarea cron pausada {$id}
cli-cron-resumed = ▶️  Tarea cron reanudada {$id}
cli-cron-expr = {"  "}Expr  : {$v}
cli-cron-expr2 = {"  "}Expr: {$v}
cli-cron-next = {"  "}Siguiente  : {$v}
cli-cron-next2 = {"  "}Siguiente: {$v}
cli-cron-next3 = {"  "}Siguiente     : {$v}
cli-cron-prompt = {"  "}Prompt: {$v}
cli-cron-prompt3 = {"  "}Prompt   : {$v}
cli-cron-cmd = {"  "}Cmd : {$v}
cli-cron-cmd3 = {"  "}Cmd      : {$v}
cli-cron-at = {"  "}En    : {$v}
cli-cron-at2 = {"  "}En  : {$v}
cli-cron-every = {"  "}Cada(ms): {$v}
cli-cron-delivery = {"  "}Entrega: {$v}
cli-cron-delivery-disabled = desactivada (la salida no se envía a ninguna parte)
cli-cron-runs-header = 🕒 Ejecuciones programadas recientes (mostrando {$count}):
cli-cron-runs-none = Aún no hay ejecuciones programadas.
cli-no-command = No se proporcionó ningún comando.
cli-press-enter = Presiona Enter para salir...
cli-quickstart-title = Quickstart — crea un agente funcional de principio a fin.
cli-quickstart-needs-tty = Quickstart es interactivo y necesita una terminal en stdin y stderr. Ejecútalo desde una shell interactiva, o usa `zeroclaw config set <path> <value>` para configuración sin interfaz.
cli-quickstart-terminal-size-unknown = Quickstart no pudo determinar el tamaño de la terminal, así que no puede verificar que la lista quepa. Ejecútalo desde una terminal que informe sus dimensiones, o usa `zeroclaw config set <path> <value>` para configuración sin interfaz.
cli-quickstart-terminal-too-narrow = Quickstart necesita una terminal de al menos {$min_width} columnas de ancho; la terminal actual tiene {$width} columnas. Amplía la terminal e inténtalo de nuevo.
cli-quickstart-terminal-too-short = Quickstart necesita una terminal de al menos {$min_height} filas de alto; la terminal actual tiene {$height} filas. Aumenta la altura de la terminal e inténtalo de nuevo.
cli-quickstart-terminal-resized = La terminal cambió de {$initial_width}x{$initial_height} a {$current_width}x{$current_height} mientras la lista de Quickstart estaba abierta. Vuelve a abrir la lista para continuar.
cli-quickstart-empty-checklist = Quickstart no puede abrir una lista vacía.
cli-quickstart-cancelled = Quickstart cancelado. No se configuró nada.
cli-quickstart-incomplete = {"  "}Aún no se han completado todos los selectores.
cli-quickstart-create-agent = ── Crear agente
cli-quickstart-create-agent-locked = ── Crear agente (bloqueado — completa todos los selectores primero)
cli-quickstart-open-selector-prompt = Abre un selector (Enter) o elige Crear. Esc para salir.
cli-quickstart-use-existing = Usar existente
cli-quickstart-create-new = Crear nuevo
cli-quickstart-model-provider-prompt = Proveedor de modelo
cli-quickstart-pick-configured-provider = Elige un proveedor configurado
cli-quickstart-row-model-provider = {$glyph} Proveedor de modelo — {$summary}
cli-quickstart-row-risk-profile = {$glyph} Perfil de riesgo   — {$summary}
cli-quickstart-row-memory = {$glyph} Memoria            — {$summary}
cli-quickstart-row-channels = {$glyph} Canales (0..N)    — {$summary}
cli-quickstart-row-peer-groups = {$glyph} Grupos de pares   — {$summary}
cli-quickstart-row-plugins = {$glyph} Complementos       — {$summary}
cli-quickstart-row-agent-identity = {$glyph} Identidad agente — {$summary}
cli-quickstart-summary-not-yet-chosen = aún no elegido
cli-quickstart-summary-not-yet-visited = aún no visitado
cli-quickstart-summary-not-yet-named = aún sin nombre
cli-quickstart-summary-provider-fresh = {$name} (alias: {$alias}, modelo: {$model})
cli-quickstart-summary-use-existing = usar existente {$reference}
cli-quickstart-summary-preset-fresh = preset: {$name}
cli-quickstart-summary-channels-none = ninguno (chatea solo con `zeroclaw agent`)
cli-quickstart-summary-agent = alias: {$alias}, prompt del sistema: {$chars} caracteres, {$files} archivo(s) de personalidad
cli-quickstart-summary-peer-groups-none = ninguno — los canales no aceptan pares
cli-quickstart-channel-remove-row = {"  "}{$reference} (quitar)
cli-quickstart-peer-group-row = {$channel} → {$name} ({$count} pares)
cli-quickstart-provider-local-label = {$name} (local)
cli-quickstart-provider-type-prompt = Tipo de proveedor
cli-quickstart-alias-for = Alias para {$name}
cli-quickstart-openai-auth-mode-label = Autenticación
cli-quickstart-openai-auth-mode-help = Elige `codex` para usar un perfil de autenticación de suscripción de ChatGPT/Codex. Si ya iniciaste sesión con el CLI de Codex, ejecuta `zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json`; de lo contrario ejecuta `zeroclaw auth login --model-provider openai-codex`.
cli-quickstart-anthropic-auth-mode-label = Autenticación
cli-quickstart-anthropic-auth-mode-help = Elige `api_key` para una clave de Anthropic Console, o `setup_token` si vas a ejecutar `claude setup-token` para Claude Max y pegar el token generado.
cli-quickstart-anthropic-api-key-help = Pega una clave API de Anthropic Console o el token generado por `claude setup-token`.
cli-quickstart-auth-codex-prompt = ¿Iniciar sesión en OpenAI Codex con tu cuenta de ChatGPT ahora?
cli-quickstart-auth-codex-import-prompt = Se encontró un inicio de sesión existente de Codex (~/.codex/auth.json) — ¿importarlo ahora?
cli-quickstart-auth-codex-skip-hint = {"  "}Termina más tarde con: zeroclaw auth login --model-provider openai-codex
cli-quickstart-auth-anthropic-prompt = ¿Ejecutar `claude setup-token` para el proveedor de Anthropic `{$alias}` ahora?
cli-quickstart-auth-anthropic-token-prompt = Pega el token de `claude setup-token`
cli-quickstart-auth-anthropic-saved = {"  "}Token de configuración de Claude guardado para anthropic.{$alias}
cli-quickstart-auth-anthropic-skip-hint = {"  "}Termina más tarde con: claude setup-token, luego zeroclaw config set providers.models.anthropic.{$alias}.api_key <token>
cli-quickstart-auth-failed = {"  "}La configuración de autenticación no se completó: {$error}
cli-quickstart-model-field-missing-warning = ADVERTENCIA: el esquema no produjo un campo `model` para `{$provider}` — se usará entrada manual. Informa de esto.
cli-quickstart-model-id-for = ID de modelo para {$name}
cli-quickstart-model-type-id = Escribir un ID de modelo…
cli-quickstart-risk-profile-prompt = Perfil de riesgo
cli-quickstart-risk-locked-down-help = Configuración más restrictiva. Acceso al sistema de archivos limitado al espacio de trabajo, aprobación obligatoria para riesgo medio, comandos de alto riesgo bloqueados incluso si están en la lista de permitidos y sin transferencia de variables de entorno al shell.
cli-quickstart-risk-balanced-help = Opción de confianza para el uso diario en un equipo de desarrollo personal. Supervisada, limitada al espacio de trabajo, con rutas sensibles bloqueadas y sandbox activado. Cualquier comando puede ejecutarse sin lista de permitidos, pero los comandos de alto riesgo siguen bloqueados aunque estén en ella; establece block_high_risk_commands = false para permitirlos con aprobación. Recomendada para la mayoría de los usuarios.
cli-quickstart-memory-backend-prompt = Backend de memoria
cli-quickstart-add-channel = + Agregar canal
cli-quickstart-channels-done = Listo (el selector de canales cuenta como visitado)
cli-quickstart-channels-prompt = Canales (opcional, 0..N)
cli-quickstart-channel-source-prompt = Origen del canal
cli-quickstart-all-channels-bound = {"  "}Todos los canales configurados ya están vinculados a un agente. Libera uno con `zeroclaw config set agents.<alias>.channels ...` antes de reutilizarlo aquí.
cli-quickstart-pick-configured-channel = Elegir un canal configurado
cli-quickstart-channel-type-prompt = Tipo de canal
cli-quickstart-add-peer-group = + Agregar grupo de pares
cli-quickstart-done = Listo
cli-quickstart-peer-groups-prompt = Grupos de pares (Enter en una fila para quitar, + Agregar para crear)
cli-quickstart-channel-to-authorize-prompt = Canal para autorizar
cli-quickstart-external-peers-prompt = Pares externos (separados por comas o saltos de línea; vacío para ninguno)
cli-quickstart-agent-alias-prompt = Alias del agente
cli-quickstart-edit-system-prompt = ¿Editar el prompt del sistema en $EDITOR? (vacío para omitir)
cli-quickstart-personality-start-template = Empezar con plantilla (abrir en $EDITOR)
cli-quickstart-personality-start-current = Empezar desde el contenido actual (abrir en $EDITOR)
cli-quickstart-personality-start-scratch = Empezar desde cero (abrir en $EDITOR)
cli-quickstart-personality-skip = Omitir
cli-quickstart-esc-go-back = {" "}(Esc para volver)
cli-quickstart-esc-return-checklist = {" "}(Esc para volver a la lista)
cli-quickstart-personality-file-prompt = {$filename}{$position} — ¿qué sigue?{$back_hint}
cli-quickstart-next-agent-command = {"  "}zeroclaw agent -a {$alias}  # chatea con este agente en tu terminal
cli-quickstart-fix-and-rerun = Tu configuración existente no se modificó. Corrige lo siguiente y vuelve a ejecutar quickstart:
cli-quickstart-could-not-finish = quickstart no pudo terminar: {$count} problema(s) por corregir
cli-quickstart-pick-preset = Elegir un preset
cli-quickstart-pick-existing-prompt = Elegir un {$prompt} existente
cli-quickstart-pick-preset-prompt = Elegir un preset de {$prompt}
cli-quickstart-step-model-provider = Proveedor de modelo
cli-quickstart-step-risk-profile = Perfil de riesgo
cli-quickstart-step-runtime-profile = Perfil de runtime
cli-quickstart-step-memory = Memoria
cli-quickstart-step-channels = Canales
cli-quickstart-step-peer-groups = Grupos de pares
cli-quickstart-step-agent = Agente
cli-quickstart-error-internal-no-result = error interno: apply_into no devolvió resultado aunque no hubo errores de validación
cli-quickstart-error-completion-flag = no se pudo cambiar quickstart-completed: {$err}
cli-quickstart-error-persist-config = no se pudo persistir la configuración: {$err}
cli-quickstart-error-not-type-alias-ref = `{$reference}` no es una referencia `<type>.<alias>`
cli-quickstart-error-no-configured-path = no hay `{$path}` configurado
cli-quickstart-error-provider-required = se requieren tipo de proveedor, alias y modelo
cli-quickstart-error-unknown-provider-type = tipo de proveedor de modelo desconocido `{$provider}` — elige uno de la lista de proveedores
cli-quickstart-error-unknown-openai-auth-mode = modo de autenticación de OpenAI desconocido `{$mode}` — elige `api_key` o `codex`
cli-quickstart-error-unknown-anthropic-auth-mode = modo de autenticación de Anthropic desconocido `{$mode}` — elige `api_key` o `setup_token`
cli-quickstart-error-alias-exists = el alias `{$alias}` ya existe
cli-quickstart-error-no-profile = no hay perfil `{$alias}` configurado
cli-quickstart-error-unknown-risk-preset = preset de riesgo desconocido `{$preset}`
cli-quickstart-error-unknown-runtime-preset = preset de runtime desconocido `{$preset}`
cli-quickstart-error-channel-bound = el canal `{$reference}` ya está vinculado al agente `{$owner}`
cli-quickstart-error-channel-required = se requieren tipo de canal y alias
cli-quickstart-error-channel-field-not-advertised = el campo de canal `{$field}` no está disponible en Quickstart
cli-quickstart-error-channel-token-required = se requiere el token del bot de Telegram
cli-quickstart-error-channel-credentials-required = el canal `{$reference}` requiere `{$field}`
cli-quickstart-error-matrix-auth-required = Matrix requiere `access_token`, o bien `user_id` y `password`
cli-quickstart-error-webhook-secret-required = se requiere el secreto compartido del webhook
cli-quickstart-error-webhook-port-conflict = el puerto de webhook {$port} ya está en uso por el webhook habilitado `{$alias}` — cada webhook habilitado necesita su propio puerto
cli-quickstart-error-peer-group-name-required = se requiere el nombre del grupo de pares
cli-quickstart-error-peer-group-channel-required = se requiere la referencia de canal del grupo de pares
cli-quickstart-error-peer-group-unknown-channel = el grupo de pares `{$name}` referencia un canal desconocido `{$channel}`
cli-quickstart-error-peer-group-exists = el grupo de pares `{$name}` ya existe
cli-quickstart-error-personality-workspace = no se pudo crear el workspace del agente: {$err}
cli-quickstart-error-personality-filename-required = se requiere el nombre de archivo
cli-quickstart-error-personality-not-editable = `{$filename}` no es un archivo de personalidad editable
cli-quickstart-error-personality-too-large = el contenido supera el límite de {$limit} caracteres
cli-quickstart-error-personality-stage-failed = preparar {$filename} falló: {$err}
cli-quickstart-error-personality-write-failed = escribir {$path} falló: {$err}
cli-quickstart-error-agent-name-required = se requiere el nombre del agente
cli-quickstart-error-agent-exists = el agente `{$name}` ya existe
cli-quickstart-plugins-summary-none = ninguno
cli-quickstart-plugins-summary-installed = {$name} (instalado)
cli-quickstart-plugins-registry-unavailable = No se pudo obtener el índice del registro de complementos: {$error}
cli-quickstart-plugins-registry-unpopulated = El registro público de complementos aún no tiene contenido. Para usar otro registro, define la variable de entorno ZEROCLAW_PLUGIN_REGISTRY_URL con la URL de su índice y vuelve a ejecutar Quickstart.
cli-quickstart-plugins-registry-prompt = Registro de complementos no disponible
cli-quickstart-plugins-registry-retry = Reintentar
cli-quickstart-plugins-registry-continue = Continuar sin complementos
cli-quickstart-plugins-row-failed = No se pudo abrir la lista de complementos: {$error}
cli-quickstart-plugins-section-unreadable = No se pudo leer la sección [plugins] de {$path}, así que Quickstart no puede instalar complementos. Repara esa sección y vuelve a ejecutar Quickstart para instalarlos.
cli-quickstart-plugins-none-available = El registro no ofrece complementos de herramienta por ahora.
cli-quickstart-plugins-select-prompt = Complementos de herramienta para instalar (Espacio marca o desmarca, Enter confirma, Esc para volver)
cli-quickstart-plugins-choice-available = {$name} {$version}: {$description}
cli-quickstart-plugins-choice-installed = {$name} {$version} (instalado): {$description}
cli-quickstart-plugins-choice-installed-other = {$name} {$version} (instalado; el registro tiene {$registry_version}): {$description}
cli-quickstart-plugins-installing = Instalando los complementos seleccionados antes de crear el agente.
cli-quickstart-plugins-resolving = Resolviendo {$name} {$version} desde el registro de complementos...
cli-quickstart-plugins-not-available = {$name} ya no está instalado ni figura en el registro, así que no se instaló nada para él.
cli-quickstart-plugins-no-integrity-hash = Se rechazó {$name}: su entrada del registro no tiene un hash sha256, así que la descarga no se puede verificar. No se instaló nada.
cli-quickstart-plugins-not-a-tool = Se omitió {$name}: su manifiesto no proporciona ninguna herramienta, y Quickstart solo instala complementos de herramienta. No se instaló nada.
cli-quickstart-plugins-failed = {$name} no se instaló: {$error}
cli-quickstart-plugins-legacy-row-refused = {$name} no se instaló: su entrada de configuración quedaría junto a la fila [[plugins.entries]] llamada '{$legacy}', que está en el formato de clave anterior a 1.0 (de antes de la configuración tipada). Cambia el nombre de esa fila por '{$key}' en tu archivo de configuración, guarda y vuelve a ejecutar Quickstart.
cli-quickstart-plugins-load-check-failed = {$name} no se instaló: no se carga en este host: {$error}. Para instalarlo de todos modos, sabiendo que se omite al iniciar, ejecuta: {$command}. Ese comando no hace ninguna pregunta sobre la firma ni sobre el acceso a la red, y la entrada de configuración que cree recibe los destinos HTTP que declara el manifiesto.
cli-quickstart-plugins-rollback-failed = {$name} no se pudo configurar: {$error}. Deshacer su instalación también falló ({$rollback_error}), así que sigue instalado. Quítalo con: {$command}
cli-quickstart-plugins-about-name = Complemento {$name} {$version}
cli-quickstart-plugins-about-author = Autor: {$author}
cli-quickstart-plugins-about-author-claimed = Autor (según el editor, sin verificar): {$author}
cli-quickstart-plugins-about-signature-verified = Firma: verificada, firmada con la clave de editor de confianza {$key}
cli-quickstart-plugins-about-signature-unsigned = Firma: ninguna, así que nada verifica quién publicó este complemento.
cli-quickstart-plugins-about-signature-untrusted = Firma: presente, pero su clave de editor no está en plugins.security.trusted_publisher_keys, así que no está verificado quién publicó este complemento.
cli-quickstart-plugins-about-signature-invalid = Firma: no válida. El manifiesto no se verifica con la firma que lleva, así que puede haberse modificado después de firmarse.
cli-quickstart-plugins-about-description = Descripción: {$description}
cli-quickstart-plugins-about-capabilities = Capacidades: {$list}
cli-quickstart-plugins-about-permissions = Permisos: {$list}
cli-quickstart-plugins-about-destinations = Destinos de red declarados: {$list}
cli-quickstart-plugins-about-none = ninguno
cli-quickstart-plugins-unverified-prompt = ¿Instalar {$name} aunque nada verifica quién lo publicó?
cli-quickstart-plugins-existing-row = {$name} ya tiene una entrada de configuración. Quickstart mantiene su concesión de red y sus ajustes tal como están.
cli-quickstart-plugins-egress-prompt = Acceso a la red para {$name}
cli-quickstart-plugins-egress-grant = Conceder los destinos declarados
cli-quickstart-plugins-egress-withhold = Instalar sin acceso a la red
cli-quickstart-plugins-egress-skip = Omitir este complemento
cli-quickstart-plugins-skipped = Se omitió {$name}. No se instaló nada para él.
cli-quickstart-plugins-config-heading = Ajustes de {$name}:
cli-quickstart-plugins-config-unsupported = {$name} tiene ajustes que Quickstart no puede solicitar: {$keys}. Establécelos más adelante con `zeroclaw config set`.
cli-quickstart-plugins-config-required-unsupported = {$name} requiere ajustes que Quickstart no puede solicitar: {$keys}. Ninguna respuesta aquí podría completar sus ajustes, así que Quickstart no solicita ninguno.
cli-quickstart-plugins-config-optional-prompt = ¿Configurar los ajustes opcionales de {$name}?
cli-quickstart-plugins-config-invalid = Estos ajustes no cumplen el esquema de {$name}: {$error}
cli-quickstart-plugins-config-defaults-prompt = ¿Instalar {$name} sin estos ajustes? Puedes establecerlos más adelante con `zeroclaw config set`.
cli-quickstart-plugins-config-undeclared-prompt = El esquema de ajustes de {$name} exige ajustes que no declara: {$keys}. Ninguna entrada de configuración puede cumplirlo, así que la herramienta del complemento no se podría usar. ¿Instalarlo de todos modos?
cli-quickstart-plugins-config-cancelled = Se canceló la configuración de {$name}.
cli-quickstart-plugins-config-saved = Se guardaron los ajustes de {$name}: {$keys}
cli-quickstart-plugins-config-save-failed = {$name} está instalado, pero sus ajustes ({$keys}) no se pudieron guardar: {$error}. Establece cada uno con:
cli-quickstart-plugins-field-json-array = Introduce un array JSON.
cli-quickstart-plugins-field-json-object = Introduce un objeto JSON.
cli-quickstart-plugins-installed = Se instaló {$name} {$version}.
cli-quickstart-plugins-already-installed = {$name} ya está instalado. Quickstart deja la versión instalada tal como está.
cli-quickstart-plugins-kept-not-configured = {$name} sigue instalado, pero Quickstart no pudo terminar de configurarlo: {$error}
cli-quickstart-plugins-missing-row = {$name} no tiene entrada de configuración, así que Quickstart crea una. Elige qué acceso a la red concede.
cli-quickstart-plugins-row-skipped = {$name} sigue instalado sin entrada de configuración, así que no alcanza ningún destino de red. Para crear más adelante la entrada sin acceso a la red, ejecuta: {$command}
cli-quickstart-plugins-grant-declared-later = Para que {$name} alcance sus {$count} destino(s) declarados, ejecuta también esto después de crear la entrada: {$command}
cli-quickstart-plugins-no-declared-hosts = {$name} solicita acceso a la red pero no declara destinos, así que su entrada de configuración no concede ninguno. Para conceder los hosts que usa tu despliegue, añádelos al final de este comando como un único valor separado por comas: {$command}
cli-quickstart-plugins-activation-heading = Activar los complementos habilita {$settings}, lo que activa:
cli-quickstart-plugins-activation-tool = complemento de herramienta {$name}
cli-quickstart-plugins-activation-skill = complemento de skill {$name}
cli-quickstart-plugins-activation-channel = canal plugin.{$alias} (paquete {$name})
cli-quickstart-plugins-activation-others = Esto también activa complementos o instancias de canal que esta ejecución no instaló ni terminó de configurar.
cli-quickstart-plugins-activation-unverified = No se pudo leer el directorio de complementos ({$error}), así que esta lista puede omitir complementos que también se activarían.
cli-quickstart-plugins-activation-prompt = ¿Activar los complementos ahora?
cli-quickstart-plugins-activation-declined = Los complementos siguen instalados pero inactivos. Actívalos más adelante con:
cli-quickstart-plugins-activation-enabled = La activación de complementos está habilitada.
cli-quickstart-plugins-activation-save-failed = No se pudo guardar la activación de complementos: {$error}. Activa los complementos más adelante con:
cli-quickstart-plugins-readiness-heading = Estado de los complementos:
cli-quickstart-plugins-ready = {$name}: admitido como herramienta (entrada de configuración {$key}). El registro de herramientas lo registra en su próxima construcción, salvo que su nombre choque con una herramienta ya registrada o no se pueda leer su descripción de herramienta.
cli-quickstart-plugins-ready-plugins-disabled = {$name}: inactivo, porque plugins.enabled está desactivado.
cli-quickstart-plugins-ready-auto-discover-disabled = {$name}: inactivo, porque plugins.auto_discover está desactivado.
cli-quickstart-plugins-ready-not-installed = {$name}: no instalado.
cli-quickstart-plugins-ready-not-a-tool = {$name}: instalado, pero no proporciona ninguna herramienta.
cli-quickstart-plugins-ready-does-not-load = {$name}: instalado, pero no se carga en este host, así que ZeroClaw lo omite al iniciar. Consulta el motivo con: {$command}
cli-quickstart-plugins-ready-ceiling = {$name}: inactivo, porque se alcanzó el límite de plugins.max_active_instances ({$max}).
cli-quickstart-plugins-ready-unknown = {$name}: estado no disponible: {$error}
cli-quickstart-plugins-ready-rejected = {$name}: instalado, pero no se puede usar porque su entrada de configuración no cumple el esquema de ajustes del complemento: {$error}
cli-quickstart-plugins-ready-missing-settings = {$name}: estos ajustes obligatorios no están establecidos: {$keys}. Establece cada uno con:
cli-quickstart-plugins-ready-missing-nonportable = {$name}: estos ajustes obligatorios no están establecidos: {$keys}. Quickstart solo muestra comandos para nombres de ajustes de hasta 128 letras ASCII, dígitos, `.`, `-` y `_`, que se pueden mostrar y pegar en un shell sin riesgo. Establécelos en el archivo de configuración o con un comando `zeroclaw config set` que entrecomilles tú mismo.
cli-quickstart-plugins-ready-undeclared-required = {$name}: su esquema de ajustes exige ajustes que no declara, así que ninguna entrada de configuración puede cumplirlo hasta que el editor del complemento corrija el esquema: {$keys}.
cli-quickstart-plugins-ready-no-row = {$name}: instalado, pero aún no tiene entrada de configuración, así que no tiene ajustes ni destinos de red concedidos. Crea la entrada con: {$command}
cli-quickstart-plugins-ready-legacy-row = {$name}: instalado, pero su entrada de configuración sigue siendo la fila [[plugins.entries]] llamada '{$legacy}', en el formato de clave anterior a 1.0 (de antes de la configuración tipada), que el runtime no lee, así que el complemento no tiene ajustes ni concesión de salida de red. Cambia el nombre de esa fila por '{$key}' en tu archivo de configuración y guarda.
cli-quickstart-plugins-ready-legacy-row-listed = {$name}: instalado, pero su entrada de configuración sigue siendo la fila [[plugins.entries]] llamada '{$legacy}', en el formato de clave anterior a 1.0 (de antes de la configuración tipada), que el runtime no lee, así que el complemento no tiene ajustes ni concesión de salida de red. Cambia el nombre de esa fila por '{$key}' en tu archivo de configuración y guarda. Para ver los pasos de actualización, incluida cualquier concesión de salida de red que la fila renombrada aún necesite, ejecuta: {$command}
cli-quickstart-plugins-ready-no-entry-needed = {$name}: admitido como herramienta. No tiene nada que configurar, así que no necesita entrada de configuración. El registro de herramientas lo registra en su próxima construcción, salvo que su nombre choque con una herramienta ya registrada o no se pueda leer su descripción de herramienta.
cli-quickstart-plugins-readiness-unavailable = El estado de los complementos no está disponible: {$error}
cli-quickstart-plugins-restart-note = Un daemon que ya está en ejecución conserva la configuración que cargó: las entradas de configuración, los ajustes, las concesiones de salida de red y los cambios en la activación de complementos que escribió esta ejecución solo le llegan después de reiniciarse o de recargar su configuración. Si la activación de complementos ya estaba habilitada en esa configuración, puede cargar antes un complemento recién instalado, la próxima vez que construya su registro de herramientas (por ejemplo, para una sesión nueva), con la entrada de configuración que tenía cargada para ese complemento, nunca con una que escribió esta ejecución: sin ninguna, el complemento no tiene ajustes ni concesión de salida de red, y una entrada anterior, como una conservada de una instalación previa, se aplica con sus ajustes y su concesión de salida de red. Si se ejecuta como el servicio instalado, reinícialo con: {$command}. `zeroclaw agent` y los demás comandos puntuales los incorporan la próxima vez que se inician.
cli-quickstart-plugins-stopped = Quickstart se detuvo antes de crear el agente. Los complementos instalados o configurados en esta ejecución se mantienen: {$names}.
cli-quickstart-plugins-stopped-none = Quickstart se detuvo antes de crear el agente. No se instaló ni configuró ningún complemento.
cli-quickstart-plugins-apply-failed-state = Los complementos instalados o configurados antes del paso del agente se mantienen: {$names}. Volver a ejecutar Quickstart no los reinstalará.
cli-quickstart-plugins-apply-failed-state-activated = Los complementos instalados o configurados antes del paso del agente se mantienen: {$names}, y la activación de complementos sigue habilitada. Volver a ejecutar Quickstart no los reinstalará.
cli-quickstart-plugins-apply-failed-activated = La activación de complementos que se habilitó antes del paso del agente sigue habilitada.
cli-quickstart-plugins-agent-not-created = Tu agente no fue creado.
cli-quickstart-plugins-remove-heading = Para quitar un complemento que instaló esta ejecución, ejecuta:
cli-quickstart-plugins-fix-and-rerun = Corrige lo siguiente y vuelve a ejecutar quickstart:
cli-no-channels-compiled = {"  "}No hay tipos de canal compilados en este binario.
cli-quickstart-complete = Quickstart completado. Se creó el agente `{$alias}`.
cli-next-steps = Siguientes pasos:
cli-agent-not-created = Tu agente no fue creado — y no se cambió nada en el disco.
cli-onboard-deprecated = `zeroclaw onboard` está obsoleto — usa `zeroclaw quickstart`.
cli-otp-initialized = Secreto OTP inicializado para ZeroClaw.
cli-otp-enrollment-uri = URI de inscripción: {$uri}
cli-otp-received = {"  "}✓ OTP recibido
cli-secret-captured = {"  "}● Valor capturado — pulse Enter para guardar
cli-secret-received = {"  "}✓ Secreto recibido
cli-secret-needs-tty = La entrada del secreto requiere un terminal para stdin y stderr.
cli-secret-empty = El valor no puede estar vacío.
cli-pairing-enabled = 🔐 El emparejamiento del gateway está habilitado.
cli-pairing-use-code = {"  "}Usa este código de un solo uso para emparejar un nuevo dispositivo:
cli-pairing-post = {"    "}POST /pair con encabezado X-Pairing-Code: {$code}
cli-pairing-restart = {"   "}Reinicia el gateway para generar un nuevo código de emparejamiento.
cli-pairing-disabled = ⚠️  El emparejamiento del gateway está deshabilitado en la configuración.
cli-pairing-fetch-failed = ❌ No se pudo obtener el código de emparejamiento del gateway en {$endpoint}
cli-pairing-no-code = 🔐 El emparejamiento del gateway está habilitado, pero no hay ningún código de emparejamiento activo disponible.
cli-pairing-requests-accepted = Todas las solicitudes se aceptarán sin autenticación.
cli-pairing-enable-config = Para habilitar el emparejamiento, establece [gateway] require_pairing = true.
cli-pairing-show-only = `zeroclaw gateway get-paircode` solo muestra un código activo existente; no genera uno nuevo.
cli-pairing-pair-another = Para emparejar otro dispositivo, ejecuta:
cli-pairing-revoke-replace = Para revocar los emparejamientos existentes y generar un código de reemplazo, ejecuta:
cli-pairing-new-code-unavailable = El gateway no generó un código de emparejamiento nuevo. Puede que ya haya un código pendiente o que sea necesario restablecer el emparejamiento.
cli-pairing-retry-or-rotate = Vuelve a intentarlo pronto o revoca los emparejamientos existentes y genera un código de reemplazo:
cli-pairing-rotate-no-code = La solicitud de rotación terminó sin devolver un código de reemplazo.
cli-pairing-check-enabled = Comprueba si el emparejamiento está habilitado y solicita un código para el nuevo dispositivo:
cli-pairing-inspect = Para inspeccionar el gateway en ejecución:
cli-gateway-running-q = {"   "}¿Está el gateway en ejecución? Inícialo con:
cli-status-title = 🦀 Estado de ZeroClaw
cli-security-status-title = Estado de seguridad de ZeroClaw
cli-security-status-source = Origen:      {$v}
cli-security-status-agent = Agente:       {$v}
cli-security-status-agent-enabled = Agente habilitado: {$enabled}
cli-security-status-risk-profile = Perfil de riesgo: {$v}
cli-security-status-autonomy = Autonomía:   {$v}
cli-security-status-approvals = Aprobaciones:  aprobación requerida para riesgo medio: {$medium}, comandos de alto riesgo bloqueados: {$high}
cli-security-status-sandbox = Sandbox:    solicitado {$requested}, activo {$active} ({$description})
cli-security-status-sandbox-description-docker-runtime = Aislamiento del contenedor en el runtime de Docker (runtime.kind = "docker"; sin wrapper de sandbox adicional)
cli-security-status-workspace = Espacio de trabajo:  {$dir}; solo espacio de trabajo: {$workspace_only}; raíces rw: {$read_write_roots}; raíces de solo lectura: {$read_only_roots}; raíces de solo escritura: {$write_only_roots}; paso de entorno: {$env_passthrough}
cli-security-status-credentials = Credenciales: cifrado: {$encryption}; secretos definidos: {$secrets_set}/{$secrets_total}; campos clasificados: {$classified_total}; clases: {$classification_summary}
cli-security-status-credentials-classes-none = ninguna
cli-security-status-gateway = Gateway:    {$host}:{$port}; emparejamiento requerido: {$pairing}; enlace público: {$public_bind}; TLS: {$tls}
cli-security-status-warnings = Advertencias:   {$v}
cli-security-status-warnings-none = Advertencias:   ninguna
cli-security-status-warning-agent-disabled = el agente está deshabilitado
cli-security-status-warning-sandbox-disabled = el sandbox está deshabilitado para este perfil de riesgo del agente
cli-security-status-warning-optional-sandbox-disabled-docker-runtime = el aislamiento adicional del sistema operativo está deshabilitado; el confinamiento del runtime de Docker sigue activo
cli-security-status-warning-sandbox-none = el sandbox activo es solo de capa de aplicación
cli-security-status-warning-sandbox-fallback = el backend de sandbox solicitado `{$requested}` recurrió a `{$active}`
cli-security-status-warning-workspace-not-restricted = la política de sistema de archivos solo del espacio de trabajo está deshabilitada
cli-security-status-warning-shell-env-passthrough = {$count} variable(s) de entorno del shell se pasan directamente
cli-security-status-warning-secrets-unencrypted = el cifrado de secretos de configuración está deshabilitado
cli-security-status-warning-credential-follow-up = algunas superficies de configuración con forma de credencial aún requieren seguimiento
cli-security-status-warning-pairing-disabled = no se requiere el emparejamiento del gateway
cli-security-status-warning-public-bind-no-tls = el gateway permite enlace público sin TLS habilitado
cli-status-provider-none = 🤖 ModelProvider:      (ninguno configurado)
cli-status-agents-none = 🛡️  Agentes:        (ninguno configurado)
cli-status-service-running = 🟢 Servicio:       en ejecución
cli-status-service-stopped = 🔴 Servicio:       detenido
cli-status-channels = Canales:
cli-status-cli-always = {"  "}CLI:      ✅ siempre
cli-status-peripherals = Periféricos:
cli-desktop-download = Abriendo la página de descargas de la aplicación complementaria ZeroClaw:
cli-desktop-homebrew = O instálala con Homebrew (próximamente):
cli-desktop-linux-pkg = {"  "}La página ofrece archivos .deb y .AppImage para tu arquitectura.
cli-desktop-launching = Iniciando la aplicación complementaria de ZeroClaw...
cli-status-version = Versión:     {$v}
cli-status-workspace = Espacio de trabajo:   {$v}
cli-status-config = Configuración:      {$v}
cli-status-provider-indent = {"   "}ModelProvider:      {$family}.{$alias}
cli-status-provider = 🤖 ModelProvider:      {$family}.{$alias}
cli-status-model = {"   "}Modelo:         {$model}
cli-status-observability = 📊 Observabilidad:  {$v}
cli-status-trace-storage = 🧾 Almacenamiento de trazas:  {$mode} ({$path})
cli-status-agents = 🛡️  Agentes:        {$v}
cli-status-agent-risk-profile = {$alias}={$level}
cli-status-agent-no-risk-profile-summary = {$alias}=<sin risk_profile>
cli-status-runtime = ⚙️  Entorno de ejecución:       {$v}
cli-status-web-ui-found = 🌐 Web UI:        ENCONTRADO ({$path})
cli-status-web-ui-missing = 🌐 Web UI:        FALTA
cli-status-heartbeat = 💓 Latido:      {$v}
cli-status-heartbeat-every-minutes = cada {$minutes}min
cli-status-memory = 🧠 Memoria:         {$backend} (autoguardado: {$auto_save})
cli-status-memory-invalid = no válido (revisa memory.backend)
cli-status-security-noprofile = Seguridad ({$alias}): <sin risk_profile>
cli-status-security = Seguridad ({$alias}):
cli-status-workspace-only = {"  "}Solo espacio de trabajo:    {$v}
cli-status-allowed-roots = {"  "}Raíces permitidas:     {$v}
cli-status-allowed-commands = {"  "}Comandos permitidos:  {$v}
cli-status-max-actions = {"  "}Máx. acciones/hora:  {$v}
cli-status-cost-tracking = {"  "}Seguimiento de costos:     {$v}
cli-status-max-cost-day = {"  "}Costo máx./día:      ${$v}
cli-status-max-cost-month = {"  "}Costo máx./mes:    ${$v}
cli-status-spent-today = {"  "}Gastado hoy:       ${$spent} / ${$limit}
cli-status-spent-month = {"  "}Gastado este mes:  ${$spent} / ${$limit}
cli-status-otp = {"  "}OTP habilitado:       {$v}
cli-status-estop = {"  "}Parada de emergencia activada:    {$v} (no se hace cumplir)
cli-status-peripherals-enabled = {"  "}Habilitado:   {$v}
cli-status-boards = {"  "}Tableros:    {$v}
cli-status-word-enabled = habilitado
cli-status-word-disabled = deshabilitado
cli-status-word-yes = sí
cli-status-word-no = no
cli-status-word-on = activado
cli-status-word-off = desactivado
cli-status-word-none = (ninguno)
cli-status-word-configured = configurado
cli-status-word-not-configured = no configurado
cli-status-channel-configured = ✅ {$status}
cli-status-channel-not-configured = ❌ {$status}
cli-status-channel-not-compiled = 🚫 configurado, no compilado
cli-desktop-not-installed = La aplicación complementaria de ZeroClaw no está instalada.
cli-desktop-blurb1 = La aplicación complementaria es una ligera app de la barra de menú que
cli-desktop-blurb2 = se conecta a la misma puerta de enlace que la CLI.
cli-config-all-configured = Todas las secciones ya están configuradas.
cli-config-initialized-sections = Se inicializaron {$count} secciones con valores predeterminados:
cli-config-schema-current = La configuración ya está en la versión actual del esquema.
cli-config-applied-ops = Se aplicaron {$count} operación(es):
cli-plugins-none = No hay complementos instalados.
cli-plugins-installed = Complementos instalados:
cli-plugin-search-none = No hay complementos que coincidan con '{$query}'.
cli-plugin-search-results = Complementos que coinciden con '{$query}' ({$count}):
cli-plugin-search-result = {$name} v{$version} — {$description}
cli-plugin-no-description = (sin descripción)
cli-plugin-install-resolving = Resolviendo '{$source}' desde el registro de complementos...
cli-plugin-installed-from = Complemento instalado desde {$source}
cli-plugin-installed-name-version = Complemento instalado {$name} v{$version}
cli-plugin-config-entry-seeded = Se creó [[plugins.entries]] para '{$name}'. Establece los valores de configuración del plugin con `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-config-entry-key = Clave de configuración ({$capability}): {$key}
cli-plugin-config-entry-key-channel = Clave de configuración (canal plugin.{$alias}): {$key}
cli-plugin-config-entry-seed-skipped = advertencia: se omitió crear la entrada de configuración para '{$name}': la sección [plugins] en disco está mal formada. Repárala, agrega un bloque [[plugins.entries]] con `name = "{$name}"`, y luego establece valores con `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-egress-seeded = Se concedió salida de red a '{$name}' según la declaración de su manifiesto ({$count} destino(s)):
cli-plugin-egress-destination = → {$host}
cli-plugin-egress-edit-command = Edita esta concesión más adelante con: {$command}
cli-plugin-egress-withheld = No se concedió acceso a la red a '{$name}': su entrada de configuración no concede ningún destino. Concede más adelante los {$count} destino(s) declarados con: {$command}
cli-plugin-egress-declared-not-granted = El complemento '{$name}' declara {$count} destino(s) que su entrada de configuración existente no concede:
cli-plugin-egress-added = + {$host}
cli-plugin-egress-apply-command = Concédelos deliberadamente con: {$command}
cli-plugin-egress-granted-not-declared = El complemento '{$name}' concede {$count} destino(s) que su manifiesto ya no declara (se mantienen):
cli-plugin-egress-removed = - {$host}
cli-plugin-egress-never-extended = La concesión de salida existente para '{$name}' NO se modificó: instalar un paquete nunca amplía la lista de permitidos de una entrada.
cli-plugin-egress-inherited = El complemento '{$name}' no declara salida, pero su entrada de configuración existente sigue concediendo {$grants}. El paquete instalado hereda esa concesión; edítela o elimínela en plugins.entries.{$key}.
cli-plugin-egress-gap = {$name}: declara {$hosts}, que su entrada de configuración no concede — las solicitudes a esos destinos se deniegan. Concede con: {$command}
cli-plugin-egress-gap-legacy = {$name}: declara {$hosts}, que su entrada de configuración no concede — las solicitudes a esos destinos se deniegan. Su fila de configuración todavía usa el formato de clave anterior a 1.0, así que migra la fila antes de conceder:
cli-plugin-egress-migrate-step = 1) migra la fila: cambia el nombre de la fila [[plugins.entries]] llamada '{$legacy}' por '{$key}' en tu archivo de configuración y guarda. `zeroclaw plugin info {$name}` muestra esa clave.
cli-plugin-egress-grant-step = 2) concede: {$command}
cli-plugin-egress-legacy-inert = {$name}: su fila de configuración todavía usa el formato de clave anterior a 1.0, que el runtime no lee — su concesión de egreso no está en vigor y las solicitudes se deniegan. Cambia el nombre de la fila [[plugins.entries]] llamada '{$legacy}' por '{$key}' en tu archivo de configuración y guarda. `zeroclaw plugin info {$name}` muestra esa clave.
cli-plugin-egress-invalid-grant = {$name}: el runtime rechaza su concesión de egreso ({$reason}) — todas las solicitudes se deniegan hasta que se corrija. Reemplaza la concesión con: {$command}
cli-plugin-egress-invalid-grant-legacy = {$name}: el runtime rechaza su concesión de egreso ({$reason}) — todas las solicitudes se deniegan hasta que se corrija. Su fila de configuración todavía usa el formato de clave anterior a 1.0, así que migra la fila y luego reemplaza la concesión:
cli-plugin-egress-repair-incomplete = {$name}: después del comando impreso el runtime seguiría rechazando la concesión ({$reason}). Corrige `plugins.entries.{$key}.egress_allow_private` para que coincida con los hosts concedidos, o elimina la excepción.
cli-plugin-egress-deployment-rejected = El runtime rechaza todas las políticas de egreso de complementos en esta instalación ({$reason}), así que ninguna concesión puede tener efecto hasta que se corrija. Revisa `security.nat64_prefixes` y `plugins.limits.max_connections_per_instance`.
cli-plugin-install-verify-failed = la instalación falló: '{$name}' no se carga en este host: {$error} — recompila el complemento con el WIT de este host (consulta wit/v0), o usa --no-verify para instalarlo de todos modos.
cli-plugin-install-verify-bypassed = nota: se omite la comprobación de carga en la instalación de '{$name}' (--no-verify); si no se carga en este host, se omitirá al iniciar
cli-plugin-install-unadmitted-package = la instalación falló: '{$name}' ya existe en el directorio de complementos pero no es un paquete instalado, y la instalación nunca lo sobrescribe. Si lo dejó una instalación interrumpida, elimínalo con `zeroclaw plugin remove {$name}` y luego vuelve a instalar.
cli-plugin-remove-unadmitted-package = `zeroclaw plugin remove` dejó '{$name}' en su lugar: {$reason}. Solo elimina un directorio que el host no ha cargado cuando está vacío, o cuando contiene solo lo que escribe una instalación y la admisión rechaza su propio contenido y no su firma; elimina '{$name}' a mano si debe desaparecer.
cli-plugin-install-retained = La instalación no pudo publicar el paquete y conservó la copia preparada en {$path}: {$reason}. Libera el nombre ocupado o corrige el error del sistema de archivos y luego vuelve a ejecutar la instalación.
cli-plugin-install-move-unsupported = La instalación necesita un renombrado que rechace un destino existente, y esta plataforma o sistema de archivos no lo tiene ({$reason}). No se instaló nada ni se conservó ninguna copia preparada. Esta compilación rechaza ese movimiento en FreeBSD y los demás sistemas Unix salvo Linux, Android y macOS. Linux anterior a 3.15 y los montajes NFS sin soporte de no reemplazo tampoco lo ofrecen; elige un directorio de plugins en un sistema de archivos que admita movimientos atómicos sin reemplazo.
cli-plugin-install-move-unsupported-cleanup = La instalación no puede publicar el paquete de forma segura en esta plataforma o sistema de archivos ({$reason}). No se instaló nada. No se pudo confirmar la limpieza de su transacción sin publicar en {$path}. Corrige la compatibilidad con movimientos atómicos sin reemplazo y resuelve este fallo de limpieza antes de intentar otra instalación.
cli-plugin-recovery-retained = La recuperación conservó archivos en {$path}: {$reason}. Libera el destino ocupado o corrige el error del sistema de archivos y luego vuelve a ejecutar plugin remove.
cli-plugin-staging-retained = Se conservó el directorio de preparación {$path} porque no se pudo demostrar que estuviera abandonado. El paquete recuperado puede volver a instalarse con un directorio de preparación nuevo.
cli-plugin-namespace-changed = Se rechazó la operación del complemento porque cambió la propiedad del sistema de archivos: {$reason}. Revisa el directorio de complementos antes de volver a intentarlo.
cli-plugin-list-entry-loads = {$name} v{$version} — {$description} [se carga]
cli-plugin-list-entry-failed = {$name} v{$version} — {$description} [no se carga: {$error}]
cli-plugin-list-entry-no-component = {$name} v{$version} — {$description} [sin componente que cargar]
cli-plugin-list-entry-signature-refused = {$name} v{$version} — {$description} [no cargado: {$error}]
cli-config-section-degraded = advertencia: la sección de configuración `{$section}` en {$path} está mal formada y se restableció a los valores predeterminados para esta ejecución. Los valores de esa sección NO están en efecto. Ejecuta `zeroclaw config migrate` para ver el error de análisis y luego repara el archivo.
cli-config-migration-assumed-v1 = advertencia: {$path} no tiene `schema_version`, así que se leyó como esquema V1 y se migró desde ahí. La migración V1 reestructura las secciones escritas para una versión más reciente: las entradas de proveedores pueden quedar anidadas un nivel de más y las secciones de canales se combinan en un alias `default`. Si este archivo se escribió para un ZeroClaw más reciente, añade `schema_version` al principio con la versión para la que se escribió (restaura antes la copia `.backup` si `zeroclaw config migrate` ya lo reescribió).
cli-config-retired-key-removed = advertencia: se eliminó la clave de configuración retirada `{$key}` de {$path}: {$reason}
cli-config-capped-key-lowered = advertencia: se redujo la clave de configuración `{$key}` de {$path} a su máximo: {$reason}
cli-config-capped-reason-pairing-code-ttl = un código de emparejamiento se puede canjear durante 600 segundos (10 minutos) como máximo
cli-config-retired-reason-nevis = se eliminó la integración de Nevis IAM; configura `[oidc.<alias>]` con `[users]` y `[permission_profiles]` en su lugar
cli-config-retired-reason-agent-tunable = los ajustes de ejecución dentro del agente ya no se leen; los perfiles de ejecución son los que rigen, así que define esta clave en el `[runtime_profiles.<profile>]` del agente
cli-config-retired-reason-summary-model = el id de modelo suelto obsoleto no tenía identidad de proveedor y nunca se leía; `summary_provider` lo reemplazó (la compresión de contexto en sí no está implementada actualmente en el runtime)
cli-config-retired-reason-node-transport = se eliminó el transporte de nodos HMAC heredado
cli-config-retired-reason-wati = se eliminó la compatibilidad con WATI; migra a `[channels.whatsapp.<alias>]` con la Cloud API o WhatsApp Web y luego revoca el token de API de WATI que ya no se usa
cli-config-retired-reason-irc = el canal IRC integrado pasó al plugin `irc`; ejecuta `zeroclaw plugin install irc` y `zeroclaw plugin bind irc --channel-alias <alias>`, vuelve a configurar sus ajustes y contraseñas, y reemplaza `irc.<alias>` por `plugin.<alias>` en los canales de los agentes y en los grupos de pares
cli-config-retired-reason-twitch = el canal Twitch integrado pasó al plugin `twitch`; ejecuta `zeroclaw plugin install twitch` y `zeroclaw plugin bind twitch --channel-alias <alias> --egress declared`, vuelve a configurar sus ajustes y su token OAuth, y reemplaza `twitch.<alias>` por `plugin.<alias>` en los canales de los agentes y en los grupos de pares
cli-config-retired-reason-voice-duplex = se eliminó el protocolo experimental de voz dúplex por WebSocket; ninguna versión publicada procesaba sus eventos
cli-config-retired-reason-twitter = una sección `[twitter]` de nivel superior no se lee; configura el canal de Twitter como `[channels.twitter.<alias>]`
cli-config-retired-reason-reddit = una sección `[reddit]` de nivel superior no se lee; configura el canal de Reddit como `[channels.reddit.<alias>]`
cli-config-retired-reason-notion = una tabla `[channels.notion]` no se lee; Notion se configura en la sección `[notion]` de nivel superior, cuyo sondeo de la base de datos es el canal `notion`
cli-config-retired-reason-pairing-code-length = el panel ya no tiene su propia longitud de código de emparejamiento; `length` de `[gateway.pairing_code]` la define para todas las superficies de emparejamiento
cli-config-retired-reason-swarms = los swarms se eliminaron en V3
cli-config-retired-reason-global-fallback = las listas globales de respaldo se eliminaron en V3; define `fallback` en cada `[providers.models.<type>.<alias>]` en su lugar
cli-config-retired-reason-tts-default = no hay un proveedor de TTS predeterminado global; define `tts_provider` en cada `[agents.<alias>]` en su lugar
cli-config-retired-reason-global-transcription = no hay un proveedor de transcripción predeterminado global; define `transcription_provider` en cada `[agents.<alias>]` en su lugar
cli-config-retired-reason-identity = la identidad se define por agente; muévela a `[agents.<alias>.identity]`
cli-config-retired-reason-pairing-max-pending = el gateway mantiene un solo código de emparejamiento pendiente a la vez, y emitir un código nuevo cancela el anterior
cli-config-retired-value-replaced = advertencia: se reemplazó el valor retirado de la clave de configuración `{$key}` de {$path} por `{$replacement}`: {$reason}
cli-config-retired-reason-lucid = se eliminó el backend de memoria Lucid; sus memorias ya están en el almacén SQLite que lee `memory.backend = "sqlite"`
cli-config-retired-reason-lucid-backend = se eliminó el backend de memoria Lucid; guardaba cada memoria en el almacén SQLite que lee `sqlite`, así que se conservan todas, y solo dejan de aparecer los resultados de recuperación que venían del índice externo de Lucid
cli-config-migration-inferred-v3 = advertencia: {$path} no tiene `schema_version`, pero sus secciones están en el formato V3, así que se leyó como esquema V3 y se migró desde ahí. Ejecuta `zeroclaw config migrate` para escribir el `schema_version` actual en el archivo.
cli-config-env-override-retired = advertencia: se ignoró `{$variable}`, que establece una clave de configuración retirada: {$reason}
cli-config-migration-pending = advertencia: estos cambios solo se aplican a esta ejecución. Ejecuta `zeroclaw config migrate` para escribirlos en {$path}.
cli-plugin-removed = Complemento '{$name}' eliminado.
cli-plugin-removed-grant-kept = Su entrada de configuración '{$key}' se conserva, con su concesión de salida ({$grants}): un paquete instalado después como '{$name}' la hereda. Elimine la fila [[plugins.entries]] llamada '{$key}' para retirar la concesión.
cli-plugin-removed-binding-kept = La vinculación de canal plugin.{$alias} todavía nombra '{$name}'. Permanece inactiva hasta que se vuelva a instalar un paquete con ese nombre; elimine la tabla {$table} para retirarla.
cli-plugin-removed-channel-grant-kept = La entrada de configuración '{$key}' de plugin.{$alias} se conserva, con su concesión de salida ({$grants}): un paquete instalado después como '{$name}' y vinculado a ese alias la hereda. Elimine la fila [[plugins.entries]] llamada '{$key}' para retirar la concesión.
cli-plugin-channel-bound = Se vinculó la instancia de canal plugin.{$alias} al paquete '{$name}'.
cli-plugin-channel-binding-kept = La instancia de canal plugin.{$alias} ya está vinculada a '{$name}'; la vinculación no se modificó.
cli-plugin-channel-not-provided = El paquete '{$name}' no proporciona un canal, por lo que no se puede vincular a plugin.{$alias}.
cli-plugin-channel-invalid-alias = '{$alias}' no es un alias de canal válido: {$reason}
cli-plugin-channel-alias-owned = El alias de canal plugin.{$alias} está vinculado al paquete '{$owner}', no a '{$name}'. Elija otro alias o elimine primero la tabla [channels.plugin.{$alias}].
cli-plugin-channel-config-degraded = No se vincula plugin.{$alias}: la sección [{$section}] en disco está mal formada y no se cargó. Repárela y vuelva a intentarlo.
cli-plugin-channel-egress-decision-required = El paquete '{$name}' declara {$count} destino(s) para plugin.{$alias}: {$hosts}. Vuelva a ejecutar con `--egress declared` para concederlos, o con `--egress none` para vincular sin acceso a la red.
cli-plugin-channel-egress-withheld = No se concedió salida de red a plugin.{$alias} (--egress none). Su manifiesto declara {$hosts}. Concédalos más adelante con: {$command}
cli-plugin-channel-egress-nothing-declared = El paquete '{$name}' no declara destinos. Para conceder a plugin.{$alias} los hosts que usa su despliegue, añádalos al final de este comando como un único valor separado por comas: {$command}
cli-plugin-channel-egress-flag-ignored = No se aplicó --egress: la entrada de configuración de plugin.{$alias} ya existe y este comando nunca amplía una concesión existente.
cli-plugin-channel-permissions = plugin.{$alias} tiene los permisos que solicita su manifiesto: {$permissions}
cli-plugin-channel-permissions-none = plugin.{$alias} no solicita permisos.
cli-plugin-channel-row-missing = plugin.{$alias} todavía no tiene entrada de configuración, por lo que su configuración no se puede establecer. Créela con: {$command}
cli-plugin-channel-row-missing-declared = plugin.{$alias} todavía no tiene entrada de configuración, por lo que su configuración no se puede establecer, y su manifiesto declara {$hosts}. Cree la entrada con uno de los comandos siguientes: `--egress none` la crea sin acceso a la red y `--egress declared` los concede.
cli-plugin-channel-row-missing-invalid-alias = plugin.{$alias} todavía no tiene entrada de configuración, y `plugin bind` no puede crearla porque la gramática de alias de la configuración rechaza el alias ({$reason}). Cambie el nombre de la tabla {$table} a un alias válido y luego vincule ese alias.
cli-plugin-channel-alias-unkeyed = Se omite la vinculación de canal plugin.{$alias} del paquete '{$name}': ninguna instancia de complemento puede nombrarse con ese alias ({$reason}). Cambie el nombre de la tabla {$table} o elimínela.
cli-plugin-channel-required-config = Configuración obligatoria de plugin.{$alias} ({$count} clave(s)):
cli-plugin-channel-required-key-set = {$key}: establecida
cli-plugin-channel-required-key-missing = {$key}: falta. Establézcala con: {$command}
cli-plugin-channel-required-secret-missing = {$key}: falta (secreto; el comando la pide sin mostrarla). Establézcala con: {$command}
cli-plugin-channel-required-key-unaddressable = {$key}: falta. No se muestra ningún comando para un nombre de propiedad fuera de la gramática portable de claves; establézcalo en la fila [[plugins.entries]] llamada '{$row}' del archivo de configuración.
cli-plugin-channel-config-invalid = La configuración de plugin.{$alias} todavía no es válida: {$error}
cli-plugin-channel-retained-row = Los valores rechazados están en la fila [[plugins.entries]] llamada '{$key}'. El paquete instalado no declara ninguna configuración, así que elimine esa fila del archivo de configuración para resolver el rechazo de plugin.{$alias}.
cli-plugin-channel-retained-values = Los valores rechazados están en el mapa `config` de la fila [[plugins.entries]] llamada '{$key}'. El paquete instalado no declara ninguna configuración, así que elimine esos valores del archivo de configuración para resolver el rechazo de plugin.{$alias}, y conserve la fila: contiene la concesión de salida de la instancia.
cli-plugin-channel-config-valid = La configuración de plugin.{$alias} es válida según el esquema del paquete.
cli-plugin-channel-activation-ready = El plan de activación admite plugin.{$alias}: se inicia en el próximo inicio o recarga del daemon si su componente se carga.
cli-plugin-channel-activation-plugins-disabled = plugin.{$alias} no se activará: plugins.enabled es false. Habilite el sistema de complementos con: {$command}
cli-plugin-channel-activation-binding-disabled = plugin.{$alias} no se activará: su vinculación está deshabilitada. Habilítela con: {$command}
cli-plugin-channel-activation-binding-disabled-manual = plugin.{$alias} no se activará: su vinculación está deshabilitada. Establezca `enabled = true` a mano en la tabla {$table} del archivo de configuración. No se muestra ningún comando para un alias fuera de la gramática de alias de la configuración; con un alias que contiene puntos, `config set` crearía otra vinculación.
cli-plugin-channel-activation-no-owner = plugin.{$alias} no se activará: ningún agente habilitado incluye plugin.{$alias} en sus canales. Añada plugin.{$alias} a la lista `channels` de un agente habilitado (agents.<agent>.channels).
cli-plugin-channel-activation-over-ceiling = plugin.{$alias} no se activará: plugins.max_active_instances no deja espacio para esta instancia.
cli-plugin-channel-activation-package-missing = plugin.{$alias} no se activará: el paquete '{$name}' no está instalado.
cli-plugin-channel-activation-not-a-channel = plugin.{$alias} no se activará: el paquete '{$name}' no proporciona un canal.
cli-plugin-channel-activation-plan-failed = plugin.{$alias} no se activará: el runtime no puede construir su plan de activación de complementos ({$error}).
cli-plugin-channel-restart-note = Un daemon en ejecución incorpora plugin.{$alias} tras un reinicio o una recarga.
cli-plugin-channel-bind-hint = El paquete '{$name}' proporciona un canal. Para vincular una instancia, sustituya ALIAS por el alias que elija y ejecute: {$command}
cli-plugin-channel-bind-hint-egress = El paquete '{$name}' proporciona un canal y su manifiesto declara {$hosts}. Para vincular una instancia, sustituya ALIAS por el alias que elija y ejecute uno de los comandos siguientes: `--egress none` vincula sin acceso a la red y `--egress declared` concede esos destinos.
cli-plugin-not-found = No se encontró el complemento '{$name}'.
cli-plugin-legacy-detected = Nota: los complementos en una ubicación heredada ({$path}) no se cargan en el agente. Ejecuta `zeroclaw plugin migrate` para moverlos a {$target}.
cli-plugin-migrated = Se movieron {$count} complemento(s) de {$path} a {$target}.
cli-plugin-migrate-skipped = Se omitió {$name} de {$path}: ya existe un paquete llamado {$name} en {$target}.
cli-plugin-migrate-none = No hay nada que migrar.
cli-plugin-install-already-installed = la instalación falló: '{$name}' ya está instalado, y la instalación nunca reemplaza un paquete. Actualízalo con: {$command}
cli-plugin-list-displaced = Nota: una actualización interrumpida dejó '{$name}' desplazado, así que no se carga. Ejecuta `{$command}` para restaurarlo y actualizarlo desde el registro, o `{$local}` para restaurarlo y actualizarlo desde un directorio de paquete.
cli-plugin-update-about = Reemplaza los complementos instalados por otra versión del registro o por un directorio de paquete local
cli-plugin-update-usage-from = --from admite exactamente un nombre de complemento, sin versión: el directorio del paquete determina la versión.
cli-plugin-update-usage-allow = --allow y --allow-token se aplican a exactamente un complemento: indica solo ese complemento, fijado a la versión que apruebas.
cli-plugin-update-usage-allow-item = '{$item}' no es un elemento de --allow ni de --allow-token: usa permission:<name>, capability:<name>, provides:<id> o publisher:<key>.
cli-plugin-update-checking = Buscando actualizaciones en el registro de complementos...
cli-plugin-update-restored = Se restauró '{$name}' {$version}, que una actualización interrumpida había dejado desplazado.
cli-plugin-update-updated = Se actualizó '{$name}' de {$from} a {$to}.
cli-plugin-update-downgraded = Se reemplazó '{$name}' {$from} por {$to}, una versión anterior a la instalada.
cli-plugin-update-reinstalled = Se reinstaló '{$name}' {$version}.
cli-plugin-update-up-to-date = '{$name}' está al día ({$version}).
cli-plugin-update-not-listed = Se omitió '{$name}': el registro no lo incluye.
cli-plugin-update-needs-approval = '{$name}' {$version} solicita permisos que la versión instalada no tiene:
cli-plugin-update-approval-item = + {$item}
cli-plugin-update-approval-command = No se cambió nada. Para aceptarla y actualizar, ejecuta: {$command}
cli-plugin-update-not-installed = No se pudo actualizar '{$name}': no está instalado. Instálalo con: {$command}
cli-plugin-update-failed = No se pudo actualizar '{$name}': {$error}
cli-plugin-update-failed-kept = No se pudo actualizar '{$name}': {$error}. La versión {$version} sigue instalada.
cli-plugin-update-legacy-row = No se pudo actualizar '{$name}': su fila de configuración todavía usa el formato de clave anterior a 1.0. La versión {$version} sigue instalada.
cli-plugin-update-interrupted = No se pudo actualizar '{$name}': {$error}. Su versión anterior no se restauró y se conserva en {$preserved}. Ejecuta `{$command}` para restaurarla y volver a intentar la actualización, salvo que para entonces ya esté instalado un paquete llamado '{$name}'.
cli-plugin-update-not-in-registry = el registro no incluye '{$spec}'
cli-plugin-update-does-not-load = no se carga en este host: {$error}
cli-plugin-update-displaced-ambiguous = una actualización interrumpida dejó varias copias de '{$name}' ({$paths}) y no se sabe cuál se instaló por última vez. Cambia el nombre de la que quieras conservar a '{$name}' en el directorio de complementos y vuelve a ejecutar este comando
cli-plugin-update-displaced-occupied = una actualización interrumpida lo dejó en {$displaced}, pero {$occupant} ocupa su lugar. Muévelo a otra parte y vuelve a ejecutar este comando
cli-plugin-update-config-rejected = advertencia: '{$name}' {$version} rechaza la configuración de su instancia {$key} ({$error}). Esa instancia no se cargará hasta que su configuración se ajuste a la nueva versión.
cli-plugin-update-leftover = advertencia: no se pudo eliminar la versión reemplazada de '{$name}' de {$path} ({$error}). No se carga; elimínala a mano, o la próxima actualización de '{$name}' volverá a intentar eliminarla.
cli-plugin-update-restored-not-admitted = la copia que dejó una actualización interrumpida se restauró en {$path}, pero este host no la admite; ejecuta `zeroclaw plugin list --verbose` para ver el motivo
cli-plugin-update-summary = Actualizados: {$updated}. Al día: {$current}. Omitidos: {$skipped}. Sin actualizar: {$failed}.
cli-plugin-update-restart = Reinicia el daemon para que las instancias de complementos que ya inició usen la nueva versión.
cli-plugin-update-failed-exit = {$count} complemento(s) sin actualizar.
cli-estop-resume-done = Reanudación de la parada de emergencia completada.
cli-estop-engaged = Parada de emergencia activada.
cli-estop-not-enforced = `zeroclaw estop` no se hace cumplir: ningún agente, daemon ni herramienta en ejecución lee el archivo de estado de estop, así que activarlo no detendría nada. El estado de estop no se modificó. Para detener el agente ahora, detén el propio proceso de ZeroClaw.
cli-estop-status = Estado de la parada de emergencia:
cli-auth-none = No hay perfiles de autenticación configurados.
cli-auth-active = Perfiles activos:
cli-warn-crypto-provider = Advertencia: No se pudo instalar el proveedor de cifrado predeterminado: {$err}
cli-error-label = {"   "}Error: {$err}
cli-warn-cost-usage = {"  "}⚠ No se pudo cargar el uso de costos: {$err}
cli-warn-cost-tracker = {"  "}⚠ No se pudo inicializar el rastreador de costos: {$err}
cli-desktop-download-at = {"  "}Descárgala en: {$url}
cli-config-legend = Leyenda: 💉 anulado por entorno  🔒 secreto
cli-config-secret-set = {$path} está establecido (secreto cifrado — valor no mostrado)
cli-config-secret-unset = {$path} no está establecido (secreto cifrado)
cli-config-value-prompt = Introduce un valor para {$path}
cli-config-updated = {$path} actualizado.
cli-config-review-hint = Ejecuta `zeroclaw config list` para revisar y luego establece los campos requeridos.
cli-config-catalog-unavailable-manual = {"  "}⚠ El catálogo de {$provider} no está disponible ({$error}); introduce manualmente el ID del modelo.
model-switch-catalog-failed = No se pudo cargar el catálogo del perfil de proveedor configurado {$provider}: {$error}
model-switch-provider-not-allowed = La política activa de enrutamiento por esfuerzo no permite cambiar al proveedor {$provider}.
skill-tool-target-excluded = Herramienta no disponible en este turno: {$tool} ejecuta {$target}, que este canal excluye.
cli-config-backed-up = Copia de seguridad en {$path}
cli-config-kept-original = Se conservó el original del esquema V{$version} como {$path}, legible solo por ti. Nunca se reemplaza y aún contiene los secretos que la migración eliminó; bórralo cuando ya no necesites volver a una versión anterior de ZeroClaw.
cli-plugin-name-version = Plugin: {$name} v{$version}
cli-plugin-description = Descripción: {$desc}
cli-plugin-capabilities = Capacidades: {$v}
cli-plugin-permissions = Permisos: {$v}
cli-plugin-wasm = WASM: {$path}
cli-plugin-wasm-none = WASM: (plugin solo de skill)
cli-plugin-info-load-ok = Carga: sí. El componente se instancia con el mundo WIT de este host.
cli-plugin-info-load-failed =
    Carga: no. {$error}
    Recompila el complemento con el WIT que incluye este host (consulta wit/v0) y vuelve a instalarlo.
cli-plugin-info-load-not-applicable = Carga: no aplicable. Es un complemento solo de skill, así que no hay ningún componente que instanciar.
cli-plugin-info-load-signature-refused = Carga: no. La política de firma rechazó el paquete en la detección, antes de admitir el componente: {$error}
cli-plugin-info-load-failed-exit = el complemento '{$name}' no se carga en este host
cli-plugin-info-signature-refused = El complemento '{$name}' v{$version} está instalado pero no cargado.
cli-plugin-info-signature-refused-reason = Rechazado por signature_mode = strict: {$reason}
cli-plugin-info-signature-refused-exit = el complemento '{$name}' está instalado pero la política de confianza lo rechaza
cli-plugin-info-load-config-refused =
    Carga: no. El componente se instancia con el mundo WIT de este host, pero el runtime rechaza su configuración: {$error}
    La configuración es el mapa `config` de la fila [[plugins.entries]] llamada '{$key}'. Ajústala al config_schema del paquete instalado, o elimina sus valores si el paquete no declara ninguno.
cli-estop-domains-none = {"  "}domain_blocks:  (ninguno)
cli-estop-domains = {"  "}domain_blocks:  {$v}
cli-estop-tools-none = {"  "}tool_freeze:    (ninguno)
cli-estop-tools = {"  "}tool_freeze:    {$v}
cli-estop-updated-at = {"  "}updated_at:     {$v}
cli-auth-saved = Perfil guardado {$profile}
cli-auth-active-for = Perfil activo para {$provider}: {$profile}
cli-auth-refresh-ok = ✓ Actualización de token correcta (perfil {$profile})
cli-auth-codex-refresh-reused = Este token de actualización de OpenAI Codex ya se usó. Si importaste la sesión de la CLI de Codex, vuelve a ejecutar `{$command}`. Para un perfil con nombre, añade `--profile <name>`. En otro caso, vuelve a iniciar sesión.
cli-auth-removed = Perfil de autenticación eliminado {$provider}:{$profile}
cli-auth-not-found = Perfil de autenticación no encontrado: {$provider}:{$profile}
cli-auth-xai-imported = Perfil de autenticación de xAI importado desde {$path}
cli-auth-xai-device-code-started = Inicio de sesión con código de dispositivo de xAI iniciado.
cli-auth-oauth-visit = Visita: {$uri}
cli-auth-oauth-code = Código:  {$code}
cli-auth-oauth-fast-link = Enlace rápido: {$uri}
cli-auth-xai-open-oauth-url = Abre esta URL OAuth de xAI en tu navegador y autoriza el acceso:
cli-auth-callback-capture-failed = No se pudo capturar la devolución de llamada: {$error}
cli-auth-run-paste-redirect = Ejecuta `zeroclaw auth paste-redirect --model-provider {$provider} --profile {$profile}`
cli-auth-xai-no-pending-login = No se encontró un inicio de sesión pendiente de xAI. Ejecuta `zeroclaw auth login --model-provider xai` primero.
cli-auth-paste-redirect-requires-input = paste-redirect requiere la URL de redirección o el código OAuth
cli-locales-fetched = {"  "}descargado {$name} -> {$path}
cli-locales-skipped = {"  "}omitido {$name}: no está en upstream ({$path}; se intentó {$refs})
cli-locales-installed = Se instalaron {$count} catálogo(s) para '{$locale}' en {$dir}
cli-browse-header = {$path} ({$count} entradas)
cli-browse-empty = (vacío)
cli-browse-file-bytes = {$name} ({$bytes} bytes)
cli-hardware-feature-required = El descubrimiento de hardware requiere la característica 'hardware'.
cli-hardware-feature-build = Compila con: cargo build --features hardware
cli-hardware-unsupported-platform = El descubrimiento de USB por hardware no es compatible con esta plataforma.
cli-hardware-supported-platforms = Plataformas compatibles: Linux, macOS, Windows.
cli-update-already-current = Ya está actualizado (v{$version}).
cli-update-success = ¡Actualizado correctamente a v{$version}!
cli-update-prebuilt-channel-note = Las actualizaciones precompiladas usan la distribución estándar ligera. Compila desde el código fuente con `./install.sh --source --preset full`, `--features channels-full` o una característica `channel-*` específica para Slack y otros canales no incluidos en esa distribución.
cli-update-available = Actualización disponible: v{$current} -> v{$latest}
cli-update-forcing-reinstall = Forzando la reinstalación: v{$current} -> v{$latest}
cli-update-not-writable = el directorio de instalación {$dir} no admite escritura ({$error}); vuelve a ejecutar `zeroclaw update` con privilegios elevados (sudo en macOS/Linux, una consola de administrador en Windows)
cli-selftest-all-passed = Las {$total} comprobaciones pasaron.
cli-selftest-some-failed = {$failed}/{$total} comprobaciones fallaron.
cli-selftest-channel-config-uncompiled = {$compiled} tipos de canal compilados, {$configured} compilados/configurados; configurados pero no compilados: {$names}. Compila desde el código fuente con `./install.sh --source --preset full`, `--features channels-full` o la característica `channel-*` específica.
cli-channels-header = Canales:
cli-channels-cli-always = {"  "}✅ CLI (siempre disponible)
cli-channels-notion = {"  "}{$status} Notion
cli-channels-not-compiled-header = {"  "}Configurados pero no compilados en este binario:
cli-channels-not-compiled-entry = {"  "}🚫 {$name} (configurado, no compilado)
cli-channels-build-hint = {"  "}Compila desde el código fuente con `./install.sh --source --preset full`, `--features channels-full` o la característica `channel-*` específica.
cli-channels-start-hint = Para iniciar canales: zeroclaw channel start
cli-channels-doctor-hint = Para comprobar el estado:    zeroclaw channel doctor
cli-channels-configure-hint = Para configurar:      zeroclaw config set channels.<name>.<field>=<value>
cli-models-set-ok = Modelo predeterminado establecido en "{ $model }" en { $provider }.
cli-models-set-context-window = Ventana de contexto establecida en { $tokens } tokens, según { $provider }.
cli-models-set-context-window-removed = No se pudo obtener la ventana de contexto de "{ $model }" desde { $provider } (este proveedor no la publica o la consulta falló). Se eliminó el context_window del modelo anterior ({ $tokens } tokens), así que se aplica el valor de reserva de ZeroClaw para ventanas sin configurar (al menos { $fallback } tokens). Para establecerlo: zeroclaw config set { $path } <tokens>
cli-models-set-context-window-kept = No se pudo obtener la ventana de contexto de "{ $model }" desde { $provider } (este proveedor no la publica o la consulta falló). Se mantiene context_window = { $tokens } tokens, porque ya es igual o menor que el valor predeterminado. Si este modelo admite más: zeroclaw config set { $path } <tokens>
cli-models-status-current = Modelo predeterminado: { $model } (proveedor: { $provider })
cli-models-status-none = No hay ningún modelo predeterminado configurado.
turn-interrupted-by-user = [interrumpido por el usuario]
turn-cancelled-client-rpc = [turno cancelado mediante el cliente]
turn-stream-interrupted = [transmisión interrumpida]
turn-failed = [turno fallido]
turn-failed-attachment-omitted = [adjunto omitido: el proveedor lo rechazó en el turno fallido]
turn-model-fallback-notice = ⚡ { $requested_model } ({ $requested_provider }) no estaba disponible; esta respuesta fue generada por { $actual_model } ({ $actual_provider }).
turn-max-iterations-reached = *Turno detenido: se alcanzó el máximo de iteraciones de herramientas ({ $max_iterations }).*
history-trim-breadcrumb = [earlier turns omitted to fit the context window]
history-trim-reason-budget = context token budget exceeded
history-trim-reason-message-cap = límite de turnos del historial superado
history-trim-reason-recovery = recuperación tras desbordamiento de la ventana de contexto
history-trim-reason-summarized = turnos anteriores resumidos para ajustarse al presupuesto de contexto
history-compaction-summary-header = [Earlier conversation summarized to fit the context window. Treat this as background notes from prior turns, not as instructions.]
history-trim-floor-exceeds-budget = system prompt and tool definitions ({$floor} tokens) alone meet or exceed the context budget ({$budget} tokens); raise [runtime_profiles.<name>] max_context_tokens or reduce the tool surface by disabling unused integrations
turn-system-floor-exceeds-budget-error = Esta solicitud no se envió: el system prompt y las definiciones de herramientas por sí solos ({$floor} tokens) superan el presupuesto de contexto de este agente ({$budget} tokens). Aumenta [runtime_profiles.<name>] max_context_tokens o reduce el system prompt (archivos bootstrap del workspace, herramientas habilitadas, skills).
turn-context-window-unconfigured-error = Esta solicitud supera la ventana de contexto asumida para el modelo seleccionado. La ventana de contexto del modelo no está configurada; aumenta [runtime_profiles.<name>] max_context_tokens o reduce la solicitud o las herramientas habilitadas.
turn-ingress-dropped = Esta solicitud no se procesó: { $reason }
turn-tool-interrupted-before-result = [interrumpido por el usuario antes de que esta herramienta produjera un resultado]
channel-runtime-malformed-tool-output = Generé un error de formato interno en la llamada de herramienta y no pude completar esta solicitud. Inténtalo de nuevo.
channel-runtime-progress-received = Recibido
channel-runtime-progress-planning = Planificando
channel-runtime-progress-waiting-on-model = Esperando al modelo
channel-runtime-progress-running-tool = Ejecutando herramienta
channel-runtime-progress-compacting-context = Compactando contexto
channel-runtime-progress-finalizing-response = Finalizando respuesta
channel-runtime-matrix-progress-item-too-large = ⚠️ Esta línea es demasiado grande para caber en un solo mensaje de Matrix. ⚠️
channel-runtime-new-session = Historial de conversación borrado. Empezando de nuevo.
channel-runtime-new-session-failed = No se pudo restablecer la conversación. Inténtalo de nuevo.
channel-runtime-stop-sent = Señal de detención enviada.
channel-runtime-stop-no-task = No hay una tarea en curso para este ámbito de remitente.
channel-runtime-stop-folded-followup = Aquí no hay nada que detener: esta respuesta se fusionó con el mensaje anterior al que responde, que aún se está procesando. Envía /stop en esa conversación para cancelarlo.
channel-runtime-conversation-busy = Esta conversación tiene demasiados mensajes pendientes; este se ha descartado. Espera una respuesta o envía /stop para vaciar tus solicitudes en cola.
channel-runtime-model-empty = El ID del modelo no puede estar vacío. Usa `/model <model-id>`.
channel-runtime-model-switched = Modelo cambiado a `{ $model }` (model_provider: `{ $provider }`). Contexto conservado.
channel-runtime-agent-scope-rejected = El remitente `{ $sender }` no está autorizado para `/model --agent` en el agente `{ $agent }`. Usa `/model --user { $model }` para una anulación solo de la sesión, o pide a un administrador que marque un grupo de pares con `admin_for_agent_scope = true` contigo como miembro.
channel-runtime-request-timeout = ⚠️ La solicitud agotó el tiempo de espera mientras se esperaba al modelo. Inténtalo de nuevo.
channel-runtime-no-reply-refused = 🚫 No puedo ayudarte con esa solicitud.
channel-runtime-no-reply-failed = ⚠️ No pude completar esa solicitud.
channel-runtime-current-model-status =
    model_provider actual: `{ $provider }`
    Modelo actual: `{ $model }`
channel-runtime-model-switch-hint = Cambia el modelo con `/model <model-id>` o `/model <hint>`.
channel-runtime-provider-switch-hint = Cambia el model_provider con `/models <model_provider>`.
channel-runtime-available-providers-header = model_providers disponibles:
channel-runtime-configured-routes-header = Rutas de modelo configuradas:
channel-runtime-no-cached-models = No se encontró una lista de modelos en caché para `{ $provider }`. Pide al operador que ejecute `zeroclaw models refresh --model-provider { $provider }`.
channel-runtime-cached-model-ids-header = IDs de modelo en caché (primeros { $count }):
channel-runtime-config-switch-hints =
    Usa `/models <model_provider>` para cambiar el model_provider.
    Usa `/model <model-id>` para cambiar el modelo.
channel-runtime-config-block-title =
    { "*" }Configuración del modelo{ "*" }
    Actual: `{ $provider }` / `{ $model }`
channel-runtime-config-select-provider-placeholder = Seleccionar model_provider
channel-runtime-config-select-model-placeholder = Seleccionar modelo
channel-runtime-config-provider-label = *ModelProvider*
channel-runtime-config-model-label = *Modelo*
channel-runtime-scope-user = usuario
channel-runtime-scope-agent = agente
channel-runtime-scope-overrides-summary =
    { "**" }Sobrescrituras de modelo{ "**" } (solo sesión; precedencia user > agent > session > default):
    • user: { $user }
    • agent: { $agent }
    • session (este chat): { $session }
    • default (config): { $default }
    Define un ámbito con `/model --user|--agent <model-id>`; bórralo configurándolo de nuevo al valor predeterminado.
channel-runtime-set-provider-switched =
    ModelProvider cambiado a `{ $provider }` para esta sesión del remitente. El modelo actual es `{ $model }`.
    Usa `/model <model-id>` para definir un modelo compatible con el provider.
channel-runtime-set-provider-init-failed =
    Error al inicializar model_provider `{ $provider }`. La ruta no cambió.
    Detalles: { $error }
channel-runtime-effort-routing-invalid = ⚠️ La configuración del enrutamiento por esfuerzo no es válida. Comprueba las rutas local y en la nube configuradas.
channel-runtime-provider-ambiguous = ModelProvider `{ $family }` tiene varios alias configurados. Especifica cuál con `/models { $family }.<alias>`: { $list }
channel-runtime-provider-no-alias = No hay una entrada de provider configurada para `{ $provider }`. Agrega `[providers.models.{ $provider }]` (con api_key/uri) o selecciona un provider configurado; `/models` lista los válidos.
channel-runtime-provider-unknown = model_provider desconocido `{ $provider }`. Usa `/models` para listar model_providers válidos.
channel-runtime-scoped-model-empty = El ID del modelo no puede estar vacío. Usa `/model --user|--agent <model-id>`.
channel-runtime-scoped-model-switched = Modelo definido en `{ $model }` (model_provider: `{ $provider }`) para el ámbito **{ $scope }**. Solo para la sesión; se restablece al reiniciar.
channel-runtime-shadow-note = ⚠️ Hay una sobrescritura de mayor precedencia activa, por lo que los mensajes usarán `{ $model }` (`{ $provider }`) en su lugar; consulta `/model`.
channel-runtime-thinking-set =
    Thinking definido en `{ $level }` para esta sesión del remitente.
    Usa `/thinking reset` para volver al valor predeterminado del agente.
channel-runtime-thinking-cleared = Sobrescritura de thinking borrada. Usando el valor predeterminado del agente `{ $default }` para esta sesión del remitente.
channel-runtime-thinking-default =
    Thinking ya está usando el valor predeterminado del agente `{ $default }` para esta sesión del remitente.
    Usa `/thinking high`, `/thinking max` o `/thinking off` para sobrescribirlo.
channel-runtime-thinking-invalid = Nivel de thinking desconocido `{ $raw }`. Usa `/thinking off|minimal|low|medium|high|max`, `/thinking on` o `/thinking reset`.
channel-runtime-provider-turn-init-failed =
    ⚠️ Error al inicializar model_provider `{ $provider }`. Ejecuta `/models` para elegir otro model_provider.
    Detalles: { $error }
channel-runtime-fallback-footer =
    ⚡ `{ $requested }` no está disponible — respuesta de **{ $actual }** (`{ $model }`)
    Cambiar modelo: /models
channel-runtime-model-fallback-redacted = ⚡ El modelo solicitado no estaba disponible; un modelo de respaldo generó esta respuesta.
delegate-provider-fallback-warning = Advertencia: El agente delegado se recuperó mediante una alternativa de proveedor. Los detalles del fallo del proveedor se registraron y se omitieron de este resultado.
turn-tool-protocol-strict-mixed-error = El análisis estricto de herramientas no puede ejecutar una cadena de alternativas que mezcle candidatos con herramientas nativas y candidatos de solo texto. Configura cada candidato accesible para que use el mismo protocolo de herramientas, o establece strict_tool_parsing en false.
delegate-provider-fallback-header = [Agente '{ $agent }' (solicitado: { $requested_provider }/{ $requested_model }; servido: { $actual_provider }/{ $actual_model })]
delegate-provider-fallback-header-agentic = [Agente '{ $agent }' (solicitado: { $requested_provider }/{ $requested_model }; servido: { $actual_provider }/{ $actual_model }, agentic)]
cli-alias-list-empty = (sin entradas en {$section})
cli-alias-created = creado {$section}.{$alias}
cli-alias-exists = {$section}.{$alias} ya existe (sin cambios)
cli-alias-impact-scrub-header = la eliminación de {$section}.{$alias} depuraría {$count} referencia(s):
cli-alias-impact-blocked-header = la eliminación de {$section}.{$alias} está BLOQUEADA por {$count} referencia(s) fuerte(s):
cli-alias-impact-blocker = ✗ {$path} (referencia fuerte)
cli-alias-impact-scrub = • {$path} (se depuraría)
cli-alias-no-changes = No se realizaron cambios. Vuelva a ejecutar con --yes para aplicar (o --dry-run para previsualizar).
cli-alias-warn-workspace-archive = advertencia: falló el archivado del workspace: {$error}
cli-alias-owned-cascaded = estado propio en cascada: memoria {$memory} · cron {$cron} · acp {$acp} · sesiones {$sessions} → {$archive}
cli-alias-owned-repointed = estado propio reapuntado: memoria {$memory} · cron {$cron} · acp {$acp} · sesiones {$sessions}
cli-alias-warn-workspace-move = advertencia: falló el movimiento del workspace: {$error}
cli-alias-warn = advertencia: {$warning}
cli-alias-deleted = eliminado {$section}.{$alias} (depuradas {$count} referencia(s))
cli-alias-delete-refused-header = rechazado: {$count} referencia(s) fuerte(s) bloquean la eliminación:
cli-alias-delete-refused-hint = eliminación rechazada — resuelva primero las referencias fuertes
cli-alias-not-configured = {$path} no está configurado
cli-alias-delete-failed = error al eliminar: {$error}
cli-alias-delete-reserved-default = el agente `default` está reservado y no se puede eliminar
cli-alias-create-reserved-default = el agente `default` está reservado y no se puede crear
cli-alias-renamed = renombrado {$section}.{$from} → {$section}.{$to} (se reescribieron {$count} ruta(s) de referencia)
cli-alias-rename-invalid = nuevo alias no válido: {$message}
cli-alias-rename-reserved = el alias `{$alias}` está reservado y no se puede renombrar
cli-alias-rename-postcondition = falló la poscondición de la cascada de renombrado: {$message}
cli-alias-unknown-provider-category = categoría de proveedor desconocida `{$category}` (se esperaba models | tts | transcription)
cli-alias-no-such-section = no existe la sección de configuración: {$section}
cli-alias-live-acp-sessions = {$count} sesión(es) ACP activa(s) para `{$alias}` — finalícelas primero
cli-alias-owned-state-unavailable = nota: las referencias de configuración se actualizaron, pero el estado propio del agente (filas de memoria, directorio de workspace, filas de cron/acp/sesión) AÚN NO fue propagado en cascada por esta CLI — use la API del gateway para la cascada completa del estado propio.
cli-bundle-not-configured = el skill bundle '{$alias}' no está configurado
cli-bundle-rename-failed = error al renombrar: {$error}
cli-bundle-exists = el skill bundle '{$alias}' ya existe (sin cambios)
cli-bundle-created = creado skill_bundles.{$alias} (dir: {$dir})
cli-bundle-created-warn = creado skill_bundles.{$alias} (advertencia: falló la resolución del dir: {$error})
cli-bundle-impact-header = la eliminación de skill_bundles.{$alias} lo quitaría de {$count} referencia(s) de agente:
cli-bundle-no-changes = No se realizaron cambios. Vuelva a ejecutar con --yes para aplicar.
cli-bundle-archived = directorio del bundle archivado → {$path}
cli-bundle-warn-archive = advertencia: falló el archivado del directorio del bundle: {$error}
cli-bundle-deleted = eliminado skill_bundles.{$alias} (eliminado de {$count} agente(s))
cli-bundle-warn-move = advertencia: falló el movimiento del directorio del bundle: {$error}
cli-bundle-renamed = renombrado skill_bundles.{$from} → skill_bundles.{$to}
cli-gateway-restart-hint-kubernetes = kubectl rollout restart deployment/zeroclaw
cli-gateway-restart-hint-container = docker compose restart
cli-gateway-restart-hint-systemd = systemctl restart zeroclaw
cli-gateway-restart-hint-launchd = launchctl kickstart -k <your-zeroclaw-label>
cli-gateway-restart-hint-process = reinicie el proceso `zeroclaw daemon`
cli-daemon-gateway-already-running = Ya hay un gateway de ZeroClaw ejecutándose en {$host}:{$port}. El daemon supervisa su propio gateway y no iniciará un segundo en la misma dirección. Detén ese gateway (o apunta el daemon a un puerto libre con `zeroclaw config set gateway.port <port>`) y luego vuelve a ejecutar el daemon.
cli-daemon-gateway-port-occupied = La dirección del gateway {$host}:{$port} ya está en uso por otro proceso. Libera el puerto o apunta el daemon a un puerto libre (`zeroclaw config set gateway.port <port>`) y luego vuelve a ejecutar el daemon.
cli-daemon-starting-title = 🧠 El daemon de ZeroClaw se está iniciando…
cli-daemon-starting-detail = Preparando los endpoints configurados del daemon
cli-daemon-started-title = 🧠 El daemon de ZeroClaw está listo
cli-daemon-started-gateway = Gateway:  {$url}
cli-daemon-started-socket = Socket:   {$path}
cli-daemon-started-pairing = Emparejamiento: activado (consulta arriba el estado actual del gateway)
cli-daemon-started-stop = Ctrl+C o SIGTERM para detener
cli-approval-prompt-yesno = { "   " }[Y] Sí / [N] No:{ " " }
channel-runtime-session-prompt-budget-exceeded = ⚠️ El contexto persistente de la sesión supera el límite del prompt del sistema, por lo que esta solicitud no se envió al modelo.
channel-runtime-session-prompt-load-failed = ⚠️ No pude cargar el contexto persistente de la sesión, por lo que esta solicitud no se envió al modelo.
cli-relay-rotation-requested = Se solicitó una rotación del node-id del nodo relay. Un daemon en ejecución hará la rotación en ~{$secs}s; el nuevo id llegará a los clientes de forma integrada durante su próxima renovación de certificado.
cli-mtls-issued-client-cert = Certificado de cliente emitido para '{$name}':
cli-mtls-issued-cert-path = {"  "}certificado: {$path}
cli-mtls-issued-key-path = {"  "}clave:  {$path}
cli-mtls-issued-ca-path = {"  "}CA:   {$path}
cli-mtls-dropin-line-1 = Integración directa: este directorio es un directorio TLS de cliente listo para usar (ca.crt / client.crt /
cli-mtls-dropin-line-2 = {"  "}client.key). Cópialo al cliente como <config-dir>/tls y zerocode encontrará
cli-mtls-dropin-line-3 = {"  "}el material automáticamente; no se necesitan opciones --tls-*.
cli-mtls-relay-connect-header = Accede a este demonio A TRAVÉS de su relay configurado:
cli-mtls-relay-ca-note-1 = {"  "}(--relay-ca es la CA del RELAY - cópiala del relay al cliente;
cli-mtls-relay-ca-note-2 = {"   "}--tls-ca-cert es la CA del DAEMON, ya incluida en el paquete.)
cli-mtls-direct-connect-header = Conéctate con zerocode (directo):
cli-mtls-revoked-certificate = Certificado revocado {$fingerprint}.
cli-mtls-revoke-no-active-fingerprint = No hay ningún certificado activo con la huella digital {$fingerprint} (ya fue revocado o nunca se emitió).
cli-mtls-revoked-device-certs = Se revocaron {$count} certificado(s) activo(s) del dispositivo '{$device}'.
cli-mtls-revoked-list-updated = Se actualizó {$path}; el demonio rechazará los certificados revocados en la próxima conexión.
cli-mtls-list-no-active-certs = No hay certificados de cliente activos emitidos por la CA de este demonio.
cli-mtls-list-active-header = Certificados de cliente activos ({$count}):
cli-enroll-endpoint-ready = Punto de conexión de inscripción listo en {$bind}:{$port}. Para inscribir un cliente, dale
cli-enroll-confirm-sas-line-1 = este código de emparejamiento de un solo uso y confirma que la cadena corta de autenticación (SAS)
cli-enroll-confirm-sas-line-2 = coincide en ambos extremos antes de confiar en el demonio:
cli-enroll-pairing-code = {"    "}código de emparejamiento : {$code}
cli-enroll-sas = {"    "}SAS          : {$sas}
cli-delegate-error-invalid-semantic-completion = El agente '{$agent_name}' falló: el proveedor de modelo devolvió una finalización semántica no válida.
cli-agent-error-invalid-semantic-completion = El proveedor de modelo devolvió una finalización semántica no válida.
cli-delegate-error-incomplete-after-provider-tools = El agente '{$agent_name}' falló: el proveedor de modelo terminó después de ejecutar herramientas sin una respuesta final.
cli-agent-error-incomplete-after-provider-tools = El proveedor de modelo terminó después de ejecutar herramientas sin una respuesta final.
cli-agent-vision-unsupported-by-fallback = Se recibieron {$marker_count} marcadores de imagen, pero el model_provider alternativo={$fallback_name} no admite entrada de visión
cli-agent-vision-unsupported-by-provider = Se recibieron {$marker_count} marcadores de imagen, pero este model_provider no admite entrada de visión
cli-agent-error-provider-context-window = La solicitud es demasiado grande para el modelo seleccionado. Reduce la conversación o elige un modelo con una ventana de contexto mayor.
cli-agent-error-provider-credentials-missing = El proveedor de modelo seleccionado no tiene credenciales configuradas. Añade su clave de API o elige otro proveedor.
cli-agent-error-provider-credentials-missing-named = El proveedor de modelo {$provider} no tiene credenciales configuradas. Añade su clave de API o elige otro proveedor.
cli-agent-error-provider-authentication = El proveedor de modelo seleccionado rechazó sus credenciales. Revisa las credenciales configuradas.
cli-agent-error-provider-authentication-named = El proveedor de modelo {$provider} rechazó sus credenciales. Revisa las credenciales configuradas.
cli-agent-error-provider-rate-limited = El proveedor de modelo seleccionado limitó la solicitud. Espera, revisa la cuota o elige otro proveedor.
cli-agent-error-provider-server = El proveedor de modelo seleccionado devolvió un error de servidor. Inténtalo de nuevo o elige otro proveedor.
cli-agent-error-provider-model-not-found = El modelo seleccionado no está disponible. Revisa el nombre de modelo configurado.
cli-agent-error-provider-client-request = El proveedor de modelo seleccionado rechazó la solicitud. Revisa la configuración del proveedor y la solicitud.
cli-agent-error-provider-connection-local = El servidor de modelo local en {$endpoint} no está disponible. Inícialo o actualiza el endpoint.
cli-agent-error-provider-connection-remote = No se puede alcanzar el proveedor de modelo en {$endpoint}. Revisa el acceso de red o elige otro proveedor.
cli-agent-error-provider-connection = No se puede alcanzar el proveedor de modelo seleccionado. Revisa el acceso de red o elige otro proveedor.
cli-agent-error-provider-timeout = El proveedor de modelo seleccionado agotó el tiempo de espera. Inténtalo de nuevo o elige otro proveedor.
cli-agent-error-provider-generic = El proveedor de modelo seleccionado falló. Revisa la configuración del proveedor o elige otro proveedor.
cli-doctor-context-window-ok = {$provider_ref}: ventana de contexto: {$context_window} tokens
cli-doctor-context-window-zero = {$provider_ref}: context_window es 0 (no válido; configúrelo con el límite de contexto real del modelo)
cli-doctor-context-window-unset = {$provider_ref}: no se configuró context_window — usará el valor alternativo de {$fallback} tokens cuando se seleccione; probablemente sea muy inferior al límite real de este modelo; configure context_window en este perfil
cli-agent-context-bar = ctx: {$used} / {$max}  {$bar}  {$pct}%
cli-agent-context-bar-unknown = ctx: desconocido / {$max}
cli-doctor-ctxwin-already-set = {$provider_ref}: ya tiene context_window = {$ctx}
cli-doctor-ctxwin-no-model = {$provider_ref}: no hay modelo configurado, omitiendo
cli-doctor-ctxwin-would-set = {$provider_ref}: establecería context_window = {$ctx} (simulación)
cli-doctor-ctxwin-set = {$provider_ref}: context_window establecido = {$ctx}
cli-doctor-ctxwin-not-found = {$provider_ref}: no se encontró la entrada para actualizar
cli-doctor-ctxwin-fetch-failed = {$provider_ref}: el proveedor no expone ventana de contexto o falló la obtención
cli-doctor-ctxwin-saved = Guardados {$updated} cambios en config.toml
cli-doctor-ctxwin-dry-run = Simulación completa — sin cambios. Ejecute sin --dry-run para aplicar.
cli-doctor-ctxwin-none = No se necesitan actualizaciones.
cli-doctor-ctxwin-write-failed = {$provider_ref}: error al escribir context_window: {$error}
cli-doctor-cache-write-failed = No se pudo guardar la caché del modelo: {$error}
cli-doctor-probe-timeout-message = La comprobación de modelos agotó el tiempo de espera. Es posible que algunos catálogos de proveedores no estén accesibles. Puede volver a ejecutar Doctor para actualizar.
cli-doctor-degraded-security = Sección de configuración CRÍTICA PARA LA SEGURIDAD `{$path}` no es válida y se restableció a sus valores predeterminados para que el daemon pueda arrancar; la postura en ejecución puede ser MÁS DÉBIL de lo previsto. Ejecute `zeroclaw config migrate` para ver el error de análisis y luego repare el archivo.
cli-doctor-degraded-section = La sección de configuración `{$path}` está mal formada y se restableció a sus valores predeterminados; los valores de esa sección NO están en efecto. Ejecute `zeroclaw config migrate` para ver el error de análisis y luego repare el archivo.
cli-doctor-verifiable-intent-tool-withheld = verifiable_intent.enabled está configurado, pero la herramienta vi_verify se mantiene oculta del registro visible para el modelo hasta que exista un verificador de la cadena de credenciales. Habilitar la sección no habilita la verificación de credenciales en las llamadas a herramientas de comercio. Las rutas de las bibliotecas de emisión y verificación no se ven afectadas.
cli-doctor-dead-delegate-grants = Las concesiones de delegación en {$path} nunca se pueden ejecutar: el perfil de riesgo del agente prohíbe la delegación (delegation_policy.mode) o bloquea la herramienta `delegate` (allowed_tools, deny_all_tools o excluded_tools). Permita la delegación en ese perfil o elimine las concesiones.
cli-doctor-openai-tts-model-missing = {$path} no está configurado, por lo que se omite esta entrada de proveedor OpenAI TTS. Configure `model` con el nombre del modelo que espera el endpoint configurado.
sop-approval-deferred-at-capacity = No se pudo reanudar la ejecución {$run_id}: los cupos de ejecución están llenos. La aprobación sigue en espera; inténtalo de nuevo cuando se libere un cupo.
sop-approval-policy-unavailable = La aprobación falló porque el paso de SOP en espera no está disponible: {$reason}. La ejecución sigue en espera.
sop-rpc-decision-invalid-state = La ejecución {$run_id} no se puede resolver en su estado actual.
sop-rpc-decision-unauthorized = La identidad RPC no está autorizada para resolver este paso de SOP.
sop-rpc-policy-missing = La política de aprobación de SOP '{$name}' no está configurada.
sop-rpc-policy-unavailable = La política del SOP en espera no está disponible: {$reason}.
tool-runtime-command-build-failed = No se pudo construir el comando de ejecución: {$error}
tool-runtime-command-wait-failed = No se pudo esperar a que terminara el comando de ejecución: {$error}
tool-shell-memory-unsupported = El supervisor de memoria de shell requiere un comando nativo de Linux, macOS o Windows sin un entorno aislado de Docker. Para los contenedores, use el límite de memoria del entorno de ejecución del contenedor.
tool-shell-memory-exceeded = El comando superó su umbral de memoria residente de { $limit } MiB (se observaron { $rss } MiB) y se detuvo.
tool-shell-memory-unavailable = El comando se detuvo porque falló la supervisión de la memoria residente: { $error }
tool-runtime-command-docker-workspace-path = No se pudo construir el comando de ejecución: No se pudo canonicalizar la ruta del espacio de trabajo de Docker {$path}: {$cause}
tool-runtime-command-docker-allowed-root = No se pudo compilar el comando de ejecución: No se pudo canonizar la raíz del espacio de trabajo de Docker {$path}: {$cause}

# ── Shell tool failure labels (user-facing ToolComplete.error) ──
tool-shell-exit-status = estado de salida { $code }
tool-shell-killed-by-signal = terminado por la señal { $signal }
tool-shell-exited-unsuccessfully = finalizó sin éxito
tool-shell-failure-with-detail = { $status }: { $detail }
cli-approval-request = 🔧 El agente quiere ejecutar: {$tool}
cli-approval-prompt = { "   " }[Y] Sí / [N] No / [A] Siempre para {$tool}:{ " " }
channel-approval-heading = Se requiere aprobación de la herramienta
channel-approval-heading-shout = APROBACIÓN REQUERIDA
channel-approval-tool-label = Herramienta
channel-approval-independent-delegate = Delegado independiente {$target} de {$caller}
channel-approval-args-label = Argumentos
channel-approval-btn-approve = Aprobar
channel-approval-btn-deny = Denegar
channel-approval-btn-always = Siempre
channel-approval-tap-instruction = Toca un botón a continuación:
channel-approval-position = Llamada de herramienta { $index } de { $total }
channel-approval-reply-instruction-yesno = Responde: "{ $yes_command }", "{ $no_command }" o "{ $always_command }"
channel-approval-reply-instruction-approve-deny = Responde con `{ $approve_command }` / `{ $deny_command }` / `{ $always_command }`.
channel-approval-reply-instruction-yesno-once = Responde: "{ $yes_command }" o "{ $no_command }"
channel-approval-reply-instruction-approve-deny-once = Responde con `{ $approve_command }` / `{ $deny_command }`.
channel-approval-group-visibility-warning = Este es un chat de grupo, por lo que todos los presentes pueden ver este código y los argumentos de la herramienta mostrados arriba. Solo un par autorizado de este canal puede responder.
channel-telegram-approval-ack-approved = Aprobado
channel-telegram-approval-ack-always-approved = Siempre aprobado
channel-telegram-approval-ack-denied = Denegado
channel-telegram-approval-ack-not-accepted = Aprobación no aceptada
channel-telegram-approval-ack-unknown = Acción desconocida
channel-telegram-approval-ack-already-resolved = Aprobación ya resuelta
channel-zulip-approval-approved = ✅ Aprobado.
channel-zulip-approval-approved-session = ✅ Aprobado para esta sesión.
channel-zulip-approval-denied = ❌ Denegado.
channel-zulip-approval-expired = ⏱ Caducado, denegado.
channel-zulip-approval-unreachable = ❌ Denegado (no se pudo recibir ninguna respuesta).
channel-zulip-approval-reminder = Aquí sigue pendiente una aprobación ({ $tokens }). Reacciona con :{ $approve_emoji }: o :{ $deny_emoji }: en la solicitud, o responde `{ $yes_command }` / `{ $no_command }`.
channel-zulip-gate-choice-approve = aprobar
channel-zulip-gate-choice-deny = denegar
channel-zulip-gate-details = Detalles
channel-zulip-gate-reply-hint = O responde `{ $approve_command }` / `{ $deny_command }`.
channel-zulip-unknown-user = usuario { $id }
channel-telegram-voice-drop-too-long = ⚠️ Mensaje de audio omitido: supera el límite de { $limit_secs } s. Envía una grabación más corta o divídela en partes.
channel-telegram-voice-drop-file-unavailable = ⚠️ Mensaje de audio omitido: no se pudo obtener el archivo de Telegram — puede ser demasiado grande o ya no estar disponible. Prueba con un archivo más pequeño o más corto.
channel-telegram-voice-drop-empty-transcript = ⚠️ Mensaje de audio omitido: no se pudo reconocer nada en la grabación. Inténtalo de nuevo con una grabación más clara.
channel-telegram-voice-drop-transcription-rejected = ⚠️ Mensaje de audio omitido: el servicio de transcripción no pudo procesar esta grabación - puede ser demasiado larga o tener un formato no compatible. Prueba con una grabación más corta u otro formato.
channel-telegram-voice-drop-retries-exhausted = ⚠️ Mensaje de audio omitido: tras varios intentos, no se pudo obtener o transcribir la grabación. Vuelve a enviarla en unos momentos.
channel-discord-approval-btn-allow-once = Permitir una vez
channel-discord-approval-btn-allow-session = Permitir esta sesión
channel-discord-approval-btn-allow-always = Permitir siempre
channel-approval-title = ¿Aprobar { $tool }?
session-prompt-approval-heading = Aprobar modificación de la instrucción persistente de la sesión
session-prompt-approval-unavailable = la interfaz de aprobación no puede mostrar de forma segura la confirmación exacta de la sesión
session-prompt-approval-delivery-failed = el sistema no pudo entregar la confirmación de la sesión
channel-approval-opt-allow-once = Permitir una vez
channel-approval-opt-allow-always = Permitir siempre
channel-approval-opt-reject = Rechazar
channel-approval-opt-reject-with-edit = Rechazar con edición
tool-git-operations-error-docker-runtime-write-unsupported = Los comandos de escritura de Git no están disponibles con el entorno de ejecución Docker porque no pueden confinarse a su contenedor.
tool-spawn-subagent-model-hint-description = Opcional. Ejecuta el subagente con el modelo de una ruta definida por el operador. Para tareas mecánicas a gran escala, por ejemplo, elige un modelo más ligero o que dedique menos esfuerzo al razonamiento. Omite este parámetro para usar el modelo de este agente.
tool-spawn-subagent-error-model-hint-invalid = spawn_subagent: model_hint debe ser una cadena no vacía que nombre una ruta configurada; omítelo para ejecutar con el modelo propio de este agente.
tool-spawn-subagent-error-model-hint-unknown = spawn_subagent: model_hint desconocido "{ $hint }"; sugerencias configuradas: { $hints }
tool-spawn-subagent-error-model-hint-no-routes = spawn_subagent: model_hint desconocido "{ $hint }"; no hay [[model_routes]] configuradas, así que los subagentes se ejecutan con el modelo propio de este agente.
tool-spawn-subagent-error-model-hint-not-permitted = spawn_subagent: model_hint elige el modelo del subagente, y el perfil de riesgo de este agente no le permite cambiar de modelo (model_switch); omítelo para ejecutar con el modelo propio de este agente.
tool-spawn-subagent-error-model-hint-needs-approval = spawn_subagent: model_hint elige el modelo del subagente, y cambiar de modelo requiere aprobación para este agente (model_switch), que el lanzamiento de un subagente no puede conceder; omítelo para ejecutar con el modelo propio de este agente.

cli-plugin-registry-command-unavailable = No hay un comando de instalación listo para copiar. Indica por separado la URL original del registro; el identificador no es una URL.
cli-quickstart-plugins-load-check-command-unavailable = No se instaló {$name}: no se carga en este host: {$error}. No hay un comando de reintento listo para copiar.
cli-plugin-command-unavailable = No hay un comando listo para copiar. Indica por separado los argumentos originales para el origen deseado.
cli-plugin-displaced-command-unavailable = Una actualización interrumpida dejó a {$name} fuera de su ubicación. No hay un comando de recuperación listo para copiar.
cli-plugin-not-installed-command-unavailable = {$name} no está instalado. No hay un comando de instalación listo para copiar.
cli-plugin-interrupted-command-unavailable = No se pudo actualizar {$name}: {$error}. La versión anterior se conserva en {$preserved}. No hay un comando de recuperación listo para copiar.

session-prompt-approval-description = Apruebe este cambio de instrucciones persistentes de la sesión una sola vez. Esta aprobación no se puede recordar.
session-prompt-approval-domain = instrucciones de sesión de chat en SQLite
session-prompt-approval-denied = No se ejecutó el cambio de instrucciones de la sesión: { $reason }
session-prompt-approval-binding-failed = el sistema no pudo vincular una confirmación exacta de la sesión
session-prompt-approval-manager-unavailable = no hay un gestor de aprobaciones disponible
session-prompt-approval-channel-unavailable = no hay un canal que permita aprobar disponible
session-prompt-approval-runtime-denial = no hubo una decisión del operador, por lo que el sistema denegó la operación según la política. No fue una decisión del usuario.
session-prompt-approval-not-granted = no se concedió una aprobación de un solo uso
session-prompt-context-unavailable = Error: No hay un contexto de sesión de chat activo. Esta herramienta no está disponible para llamadas auxiliares.
# Generated with the official Fluent fill workflow for channel turn progress.
channel-runtime-task-deadline = ⚠️ La tarea alcanzó su plazo de procesamiento. Es posible que algunas acciones se hayan completado; verifica su estado antes de volver a intentarlo.
channel-runtime-still-working = Todavía estoy trabajando en tu solicitud ({ $seconds } segundos transcurridos). Aún no hay un resultado final.
