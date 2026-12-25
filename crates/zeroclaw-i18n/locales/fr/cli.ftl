cli-about = L'assistant IA le plus rapide et le plus léger.
cli-no-command-provided = Aucune commande fournie.
cli-try-quickstart = Essayez `zeroclaw quickstart` pour créer votre premier agent.
cli-quickstart-about = Créez votre premier agent de bout en bout
cli-agent-about = Démarrer la boucle de l'agent IA
cli-gateway-about = Gérer le serveur de passerelle (webhooks, websockets)
cli-acp-about = Démarrer le serveur ACP (JSON-RPC 2.0 sur stdio)
cli-daemon-about = Démarrer le daemon autonome à exécution longue
cli-service-about = Gérer le cycle de vie du service OS (service utilisateur launchd/systemd)
cli-doctor-about = Exécuter des diagnostics sur le daemon, le planificateur et l'actualisation des canaux
cli-status-about = Afficher l'état du système (détails complets)
cli-status-format-local-health = Format de sortie : « exit-code » renvoie 0 si le démon local répond à health avec l’état du démon « ok », et 1 sinon.
cli-estop-about = Arrêt d'urgence (non appliqué : toute forme de cette commande est refusée)
cli-cron-about = Configurer et gérer les tâches planifiées
cli-models-about = Gérer les catalogues de modèles des fournisseurs
cli-providers-about = Lister les fournisseurs d'IA pris en charge
cli-channel-about = Gérer les canaux de communication
cli-integrations-about = Parcourir plus de 50 intégrations
cli-integrations-unknown = Intégration inconnue : {$name}. Consultez le README pour connaître les intégrations prises en charge ou exécutez {$quickstart} pour configurer un fournisseur de modèles, puis utilisez {$channel_config} pour les canaux.
cli-integrations-category-heading = Catégorie
cli-integrations-category-chat = Fournisseurs de chat
cli-integrations-category-ai-model = Modèles d’IA
cli-integrations-category-tools-automation = Outils et automatisation
cli-integrations-category-platform = Plateformes
cli-integrations-status-heading = Statut
cli-integrations-status-active = Actif
cli-integrations-status-available = Disponible
cli-integrations-setup-heading = Configuration
cli-integrations-setup-macos-heading = Configuration (macOS uniquement)
cli-integrations-builtin-heading = Intégrée
cli-integrations-chat-telegram-prepare = Contactez {$botfather} sur {$channel} pour créer un bot et obtenir son jeton.
cli-integrations-chat-discord-prepare = Créez un bot sur {$url}, obtenez son jeton et activez l’intent {$intent}.
cli-integrations-chat-slack-prepare = Créez une application sur {$url}, configurez les autorisations du bot, activez Socket Mode et créez un jeton d’application, puis installez l’application pour obtenir le jeton du bot.
cli-integrations-chat-configure = Lancez {$command}, ouvrez Configuration et configurez une instance de {$channel} avec ses identifiants.
cli-integrations-chat-bind = Associez l’alias du canal à un agent et vérifiez les accès des groupes de pairs.
cli-integrations-chat-enable = Activez l’instance du canal uniquement après avoir vérifié ses paramètres et ses accès.
cli-integrations-chat-imessage-transport = Envoie les messages par automatisation AppleScript et les reçoit en lisant la base de données locale de Messages.
cli-integrations-chat-imessage-permissions = Autorisez l’accès Automatisation de macOS pour contrôler Messages et l’accès complet au disque pour lire la base de données de Messages.
cli-integrations-chat-generic-setup = Lancez {$command}, ouvrez Configuration, configurez les champs requis, le routage et les accès de {$channel}, vérifiez les réglages, puis activez-le.
cli-skills-about = Gérer les compétences (capacités définies par l'utilisateur)
cli-plugin-about = Gérer les plugins WASM
cli-sop-about = Gérer les procédures opérationnelles standard (SOP)
cli-migrate-about = Migrer les données depuis d'autres runtimes d'agents
cli-auth-about = Gérer les profils d'authentification des abonnements fournisseur
cli-hardware-about = Découvrir et analyser le matériel USB
cli-peripheral-about = Gérer les périphériques matériels
cli-memory-about = Gérer les entrées de mémoire de l'agent
cli-config-about = Gérer la configuration de ZeroClaw
cli-update-about = Vérifier et appliquer les mises à jour de ZeroClaw
cli-self-test-about = Exécuter les tests d'autodiagnostic
cli-completions-about = Générer des scripts d'achèvement de shell
cli-desktop-about = Lancer l'application de bureau compagnon, ou ouvrir sa page de téléchargement
cli-config-schema-about = Afficher le schéma JSON complet de la configuration sur stdout
cli-config-list-about = Lister toutes les propriétés de configuration avec leurs valeurs actuelles
cli-config-get-about = Obtenir la valeur d'une propriété de configuration
cli-config-set-about = Définir une propriété de configuration (les champs secrets demandent automatiquement une entrée masquée)
cli-config-init-about = Initialiser les sections non configurées avec les valeurs par défaut (enabled=false)
cli-config-migrate-about = Migrer config.toml vers la version actuelle du schéma sur le disque (conserve les commentaires)
cli-service-install-about = Installer l'unité de service daemon pour le démarrage automatique et la redémarrage
cli-service-start-about = Démarrer le service daemon
cli-service-stop-about = Arrêter le service daemon
cli-service-restart-about = Redémarrer le service daemon pour appliquer la dernière configuration
cli-service-status-about = Vérifier l'état du service daemon
cli-service-uninstall-about = Désinstaller l'unité de service daemon
cli-service-logs-about = Suivre les日志 du service daemon
cli-channel-list-about = Lister tous les canaux configurés
cli-channel-start-about = Démarrer tous les canaux configurés
cli-channel-doctor-about = Exécuter des vérifications de santé pour les canaux configurés
cli-channel-add-about = Ajouter une nouvelle configuration de canal
cli-channel-remove-about = Supprimer une configuration de canal
cli-channel-send-about = Envoyer un message ponctuel à un canal configuré
cli-wechat-pairing-required = 🔐 Appairage WeChat requis. Code de liaison à usage unique : {$code}
cli-wechat-send-bind-command = Envoyez `{$command} <code>` depuis votre WeChat.
cli-wechat-qr-login = 📱 Connexion QR WeChat ({$attempt}/{$max})
cli-wechat-scan-to-connect = Scannez avec WeChat pour vous connecter.
cli-wechat-qr-url = URL du QR : {$url}
cli-wechat-qr-expired-giving-up = Le code QR WeChat a expiré {$max} fois, abandon.
cli-wechat-qr-fetch-failed = Échec de la récupération du code QR WeChat.
cli-wechat-qr-fetch-status-failed = Échec de la récupération du code QR WeChat ({$status}) : {$body}
cli-wechat-missing-response-field = {$field} manquant dans la réponse WeChat.
cli-wechat-scanned-confirm = 👀 Scanné ! Confirmez sur votre téléphone...
cli-wechat-qr-expired-refreshing = ⏳ Code QR expiré, actualisation...
cli-wechat-login-confirmed-missing-field = Connexion confirmée mais {$field} manquant.
cli-wechat-connected = ✅ WeChat connecté !
cli-wechat-bound-success = ✅ Compte WeChat lié avec succès. Vous pouvez maintenant parler à ZeroClaw.
cli-wechat-invalid-bind-code = ❌ Code de liaison invalide. Veuillez réessayer.
cli-wechat-bind-denied = ❌ Ce compte est bloqué par une entrée `ignore` dans la configuration. Demandez à l'opérateur de la supprimer, puis réessayez avec le même code.
cli-wechat-bind-not-saved = ❌ Impossible d'enregistrer la liaison, rien n'a changé. Votre code reste valide ; demandez à l'opérateur de vérifier le fichier de configuration, puis réessayez.
cli-skills-list-about = Lister toutes les compétences installées
cli-skills-audit-about = Auditer un répertoire source de compétence ou une compétence installée
cli-skills-audit-failed = L'audit des compétences a échoué.
cli-skills-install-about = Installer une nouvelle compétence à partir d'une URL ou d'un chemin local
cli-skills-remove-about = Supprimer une compétence installée
cli-skills-test-about = Exécuter la validation TEST.sh pour une compétence (ou toutes les compétences)
cli-skills-review-summary = { "  " }💾 Revue de compétence : {$summary}
cli-skills-install-start = Installation du skill depuis : {$source}
cli-skills-install-resolving-registry = { "  " }Résolution de '{$source}' depuis le registre de skills...
cli-skills-install-resolving-extra-registry = { "  " }Résolution de '{$source}' depuis le registre '{$registry}'...
cli-skills-install-skill-requires-git = --skill <name> nécessite une URL de dépôt Git comme source (valeur reçue : '{$source}')
cli-skills-install-catalog-failed = échec de l’installation de la compétence '{$skill}' depuis le catalogue {$source}
cli-skills-install-invalid-skill-name = nom de compétence '{$skill}' invalide pour --skill : utilisez un nom de compétence seul (lettres, chiffres, '-', '_')
cli-skills-install-catalog-clone-failed = échec du clonage du catalogue de compétences {$url}
cli-skills-install-skill-not-in-catalog-empty = compétence '{$skill}' introuvable dans {$url} : aucun répertoire skills/, ou celui-ci est vide
cli-skills-install-skill-not-in-catalog =
    compétence '{$skill}' introuvable dans {$url}.
    Compétences disponibles : {$available}
cli-skills-install-catalog-root-symlink = le catalogue de compétences {$url} contient un répertoire skills/ symbolique ; refus d’inspection
cli-skills-install-catalog-root-escapes = le catalogue de compétences {$url} contient un répertoire skills/ dont le chemin pointe en dehors du catalogue cloné ; refus d’inspection
cli-skills-install-catalog-skill-symlink = la compétence '{$skill}' dans {$url} est un lien symbolique ; les compétences du catalogue doivent être de vrais répertoires à l’intérieur du dépôt
cli-skills-install-catalog-skill-escapes = la compétence '{$skill}' dans {$url} se résout en dehors du catalogue cloné ; refus d’installation
cli-skills-install-git-failed = échec de l'installation de la source de compétence git : {$source}
cli-skills-install-registry-failed = échec de l'installation de la compétence depuis le registre : {$source}
cli-skills-install-extra-registry-failed = échec de l'installation de la compétence depuis le registre supplémentaire : {$source}
cli-skills-install-local-failed = échec de l'installation de la source de compétence locale : {$source}
cli-skills-install-installed-audited = { "  " }{$status} Skill installé et audité : {$path} ({$files} fichiers analysés)
cli-skills-install-security-audit-completed = { "  " }Audit de sécurité terminé avec succès.
cli-skills-install-into-bundle = { "  " }Installé dans le lot '{$alias}'. Les agents qui répertorient ce lot dans skill_bundles le chargeront.
cli-skills-install-global-note = { "  " }Note : installé dans le répertoire global des compétences, qu'aucun agent ne charge automatiquement. Relancez avec --bundle <alias>, ou assignez un lot à un agent, pour le rendre chargeable.
cli-skills-removed-archived = { "  " }{$status} Compétence '{$name}' retirée du lot '{$bundle}' (archivée sous shared/skills/_deleted/).
cli-skills-removed-global = { "  " }{$status} Compétence '{$name}' retirée du répertoire global des compétences.
cli-skills-install-tier-official = Installation de {$name} v{$version} — Officiel (maintenu par zeroclaw-labs)
cli-skills-install-tier-community =
    Installation de {$name} v{$version} — Soumission communautaire
    Ce skill n'est pas audité par ZeroClaw. Examinez le contenu du skill
    et exécutez `zeroclaw skills audit {$name}` avant d'accorder des
    permissions ou de l'exécuter en production.
cli-skills-add-scaffolded = Skill {$target} échafaudé dans {$dir}
cli-skills-bundle-add-prompt =
    Pour créer le skill-bundle '{$alias}' avec le répertoire '{$dir}', exécutez :
    zeroclaw config map-key skill-bundles {$alias}
    zeroclaw config set skill-bundles.{$alias}.directory {$dir}

    (La création directe de bundle via `zeroclaw skills bundle add` dupliquerait la surface de mutation de configuration.)
cli-skills-bundle-remove-prompt =
    Pour supprimer le skill-bundle '{$alias}', exécutez :
    zeroclaw config map-key-delete skill-bundles {$alias}

    (Supprime l'entrée de configuration ; le répertoire du bundle sur le disque reste en place.)
cli-skills-bundle-list-empty =
    Aucun bundle de skills configuré.
    Créez-en un : zeroclaw config set skill-bundles.default.directory shared/skills/default
cli-skills-bundle-list-header = Bundles de skills ({$count}) :
cli-skills-bundle-entry = {$alias} -> {$dir}
cli-skills-bundle-include = inclure : {$values}
cli-skills-bundle-exclude = exclure : {$values}
cli-skills-bundle-show-no-skills = (aucun skill installé)
cli-skills-bundle-show-skills-header = skills ({$count}) :
cli-skills-bundle-show-skill = {$name} : {$description}
cli-cron-list-about = Lister toutes les tâches planifiées
cli-cron-add-about = Ajouter une nouvelle tâche planifiée récurrente
cli-cron-add-at-about = Ajouter une tâche unique qui se déclenche à un moment UTC spécifique
cli-cron-add-every-about = Ajouter une tâche qui se répète à un intervalle fixe
cli-cron-once-about = Ajouter une tâche unique qui se déclenche après un délai à partir de maintenant
cli-cron-remove-about = Supprimer une tâche planifiée
cli-cron-update-about = Mettre à jour un ou plusieurs champs d'une tâche planifiée existante
cli-cron-pause-about = Mettre en pause une tâche planifiée
cli-cron-resume-about = Reprendre une tâche en pause
cli-auth-login-about = Se connecter avec OAuth (OpenAI Codex, Gemini ou xAI)
cli-auth-refresh-about = Actualiser le jeton d'accès OAuth avec le jeton d'actualisation
cli-auth-logout-about = Supprimer le profil d'authentification
cli-auth-use-about = Définir le profil actif pour un fournisseur
cli-oidc-unknown-alias = Aucune entrée [oidc.{ $alias }] dans la configuration. Entrées configurées : { $known }
cli-oidc-device-visit = Pour vous connecter, ouvrez { $uri } et saisissez le code { $code }
cli-oidc-device-waiting = En attente de l'approbation du fournisseur d'identité (le code expire dans { $seconds } secondes)...
cli-oidc-device-expired = Le code d'appareil a expiré avant l'approbation ; relancez la commande.
cli-oidc-enrolled = Enrôlé auprès de [oidc.{ $alias }]. Le jeton d'accès est sur stdout ; présentez-le comme auth_token dans la négociation RPC ou exportez-le comme ZEROCLAW_AUTH_TOKEN.
cli-oidc-token-expiry = Le jeton expire dans { $seconds } secondes.
cli-oidc-browser-open = Ouverture de votre navigateur pour vous connecter. Si rien ne s'ouvre, visitez :
    { $uri }
cli-oidc-browser-waiting = En attente de la fin de la connexion dans le navigateur...
cli-user-about = Gérer la liste locale des utilisateurs ([users.<name>]) et leurs mots de passe
cli-user-list-about = Lister les entrées utilisateur et les moyens d'authentification de chacune (jamais un hash)
cli-user-add-about = Ajouter une entrée à la liste des utilisateurs
cli-user-passwd-about = Définir ou remplacer le mot de passe d'une entrée utilisateur
cli-user-disable-password-about = Retirer le mot de passe d'une entrée utilisateur qui a aussi un uid
cli-user-remove-about = Supprimer une entrée de la liste des utilisateurs
cli-user-hash-password-about = Afficher le hash d'un mot de passe pour une configuration gérée par d'autres outils ; le hash est la seule sortie sur stdout
cli-user-password-prompt = Nouveau mot de passe
cli-user-password-confirm = Saisissez à nouveau le mot de passe
cli-user-password-mismatch = Les deux mots de passe ne correspondent pas.
cli-user-password-stdin-empty = Aucun mot de passe n'a été lu sur l'entrée standard.
cli-user-password-too-short = Le mot de passe doit comporter au moins { $min } caractères.
cli-user-password-too-long = Le mot de passe doit comporter au plus { $max } octets.
cli-user-exists = users.{ $name } existe déjà. Utilisez `zeroclaw user passwd { $name }` pour changer son mot de passe.
cli-user-not-found = Aucune entrée [users.{ $name }].
cli-user-roster-degraded = Une partie de { $path } n'a pas pu être chargée ({ $sections }) ; la liste des utilisateurs ne peut donc pas être lue ni modifiée sans risque. Réparez-la à la main, puis relancez la commande.
cli-user-added = users.{ $name } ajouté.
cli-user-password-set = Mot de passe défini pour users.{ $name }.
cli-user-password-removed = Mot de passe retiré de users.{ $name }.
cli-user-no-password = users.{ $name } n'a pas de mot de passe.
cli-user-password-only-credential = users.{ $name } n'a pas d'uid : son mot de passe est donc son seul moyen d'authentification. Supprimez plutôt l'entrée avec `zeroclaw user remove { $name }`.
cli-user-removed = users.{ $name } supprimé.
cli-user-password-auth-off = La connexion par mot de passe est désactivée. Définissez security.password_auth.enabled = true pour l'activer.
cli-user-list-empty = Aucune entrée [users] n'est configurée.
cli-user-list-row = { $name } : principal { $principal }, uid { $uid }, mot de passe { $password }, profils { $profiles }
cli-user-list-password-set = défini
cli-user-list-no-uid = aucun
cli-user-list-no-password = aucun
cli-user-add-needs-credential = users.{ $name } a besoin d'un moyen d'authentification : indiquez --uid, --password ou --password-stdin.
cli-user-config-changed = { $path } a changé pendant l'exécution de cette commande ; rien n'a été écrit. Relancez la commande.
cli-user-live-entry-exists = users.{ $name } n'est pas dans config.toml, mais le daemon en cours d'exécution la détient encore : un changement attend un rechargement. Redémarrez le daemon, puis relancez la commande.
cli-user-live-entry-missing = users.{ $name } est dans config.toml, mais le daemon en cours d'exécution ne l'a pas encore chargée : un changement attend un rechargement. Redémarrez le daemon, puis relancez la commande.
cli-user-live-entry-changed = La liste des utilisateurs du daemon en cours d'exécution a changé pour users.{ $name } pendant l'exécution de cette commande ; rien n'a donc été écrit. Relancez la commande.
cli-user-live-roster-unread = Le daemon en cours d'exécution n'a pas laissé cette commande voir sa liste des utilisateurs ({ $detail }) ; users.{ $name } n'a donc pas pu y être vérifié et rien n'a été écrit. Lancez la commande avec un compte auquel le daemon accorde la lecture de la configuration.
cli-user-password-unassigned = Le mot de passe contient un caractère qu'Unicode n'attribue pas encore ; sa normalisation pourrait donc changer. Choisissez un autre caractère.
cli-user-env-overrides = Des variables d'environnement modifient { $paths } ; la vérification des utilisateurs ne correspondrait donc pas à { $path }. Supprimez-les, puis relancez la commande.
cli-user-password-stdin-terminal = --password-stdin lit un tube ou un fichier ; taper le mot de passe ici dans un terminal l'afficherait. Pour le saisir à une invite masquée, passez --password à add, ou omettez --password-stdin avec passwd et hash-password.
cli-user-password-not-utf8 = Le mot de passe n'est pas en UTF-8 valide.
cli-auth-list-about = Lister les profils d'authentification
cli-auth-status-about = Afficher le statut d'authentification avec le profil actif et les informations d'expiration du jeton
cli-memory-list-about = Lister les entrées de mémoire avec des filtres optionnels
cli-memory-get-about = Obtenir une entrée de mémoire spécifique par clé
cli-memory-stats-about = Afficher les statistiques et l'état de santé du backend mémoire
cli-memory-clear-about = Effacer les mémoires par catégorie, par clé, ou tout effacer
cli-memory-clear-unsupported-backend = memory clear n'est pas pris en charge pour le backend en ajout seul '{$backend}' ; passez à un backend supprimable (sqlite ou postgres)
cli-estop-status-about = Non appliqué : la commande est refusée
cli-estop-resume-about = Non appliqué : la commande est refusée
cli-models-refresh-about = Actualiser et mettre en cache les modèles du fournisseur
cli-models-list-about = Lister les modèles mis en cache pour un fournisseur
cli-models-set-about = Définir le modèle par défaut dans la configuration
cli-models-status-about = Afficher la configuration actuelle du modèle et l'état du cache
cli-doctor-models-about = Sonder les catalogues de modèles à travers les fournisseurs et signaler la disponibilité
cli-doctor-traces-about = Interroger les événements de trace d'exécution (diagnostics d'outils et réponses de modèle)
cli-doctor-update-context-windows-about = Mettre à jour context_window dans config.toml depuis les endpoints /models du fournisseur
cli-hardware-discover-about = Énumérer les dispositifs USB et afficher les cartes connues
cli-hardware-introspect-about = Inspecter un appareil par son numéro de série ou son chemin de dispositif
cli-hardware-info-about = Obtenir les informations de puce via USB en utilisant probe-rs via ST-Link
cli-peripheral-list-about = Lister les périphériques configurés
cli-peripheral-add-about = Ajouter un périphérique en fonction du type de carte et du chemin de transport
cli-peripheral-flash-about = Flasher le firmware de ZeroClaw sur une carte Arduino
cli-sop-list-about = Lister les SOP (Procédures Opérationnelles Standard) chargées
cli-sop-validate-about = Valider les définitions des SOP
cli-sop-show-about = Afficher les détails d'une SOP
cli-migrate-openclaw-about = Importer la mémoire d'un espace de travail OpenClaw vers cet espace de travail ZeroClaw
cli-migrate-openclaw-qdrant-unsupported = Qdrant n’est actuellement pas pris en charge comme cible de migration OpenClaw. Définissez memory.backend sur sqlite ou markdown, puis réessayez.
cli-migrate-openclaw-target-agent = Agent : {$alias}
cli-migrate-openclaw-agent-markdown-unsupported = --agent n’est pas pris en charge avec le backend de mémoire markdown
cli-migrate-openclaw-agent-not-configured = L’agent '{$alias}' n’est pas configuré. Agents configurés : {$agents}
cli-migrate-openclaw-no-agents = (aucun)
cli-migrate-openclaw-agent-choice-required = Plusieurs agents sont configurés ({$agents}) ; passez --agent <alias> pour choisir celui qui reçoit la mémoire importée
cli-migrate-openclaw-agent-backend-incompatible = L’agent '{$alias}' utilise le backend de mémoire {$backend} et ne peut pas lire la mémoire importée dans le stockage {$store} de l’installation. Choisissez un agent qui utilise le stockage de l’installation, ou modifiez agents.{$alias}.memory.backend avant la migration.

# migrate session-ownership (commande d'administration opérateur)
cli-migrate-session-ownership-about = Complète les métadonnées de propriété des sessions antérieures à la migration
cli-migrate-session-ownership-list-help = Lister les sessions sans propriétaire sans les attribuer
cli-migrate-session-ownership-claim-help = Revendiquer une session par sa clé. L’option --agent-alias doit désigner le nouveau propriétaire
cli-migrate-session-ownership-agent-alias-help = Attribuer la session à l’agent qui porte cet alias
cli-migrate-session-ownership-yes-help = Ignorer la demande de confirmation
cli-migrate-session-ownership-err-open-backend = ouvrir le backend de sessions
cli-migrate-session-ownership-err-backend-unsupported = le backend de sessions n'implémente pas la réclamation atomique de propriétaire ; refus d'exécution plutôt que de retomber sur un « lecture puis écrasement » non atomique (risque d'écraser silencieusement un propriétaire concurrent). Relancez la commande sur un backend qui implémente le contrat (par ex. sqlite) ou ajoutez d'abord le support de la réclamation atomique à ce backend.
cli-migrate-session-ownership-err-missing-alias = --claim requiert --agent-alias <alias> pour enregistrer un propriétaire ; refus d'écrire sans agent cible, car la session serait définitivement inaccessible
cli-migrate-session-ownership-confirm-claim = Revendiquer la session « {$key} » pour l'agent « {$alias} » ? [y/N]
cli-migrate-session-ownership-aborted = Annulé.
cli-migrate-session-ownership-claimed-one = La session « {$key} » appartient désormais à l'agent « {$alias} ».
cli-migrate-session-ownership-err-already-owned = la session « {$key} » appartient déjà à l'agent « {$existing} » ; utilisez --agent-alias « {$existing} » ou effacez d'abord la propriété
cli-migrate-session-ownership-err-write = écrire la propriété de la session « {$key} »
cli-migrate-session-ownership-err-unknown-agent = alias d'agent inconnu « {$alias} » ; ce n'est pas un agent configuré — refus d'écrire une propriété qui serait définitivement inaccessible
cli-migrate-session-ownership-err-unknown-session = la session « {$key} » n'existe pas ; refus de créer une session fantôme
cli-migrate-session-ownership-none-found = Aucune session non vide sans propriétaire trouvée.
cli-migrate-session-ownership-found-count = {$count} session(s) non vide(s) sans propriétaire trouvée(s) :
cli-migrate-session-ownership-list-header = Sessions non vides sans propriétaire :
cli-migrate-session-ownership-list-item = {$key}  ({$count} messages)
cli-migrate-session-ownership-prompt-alias = Alias d'agent à assigner comme propriétaire :
cli-migrate-session-ownership-no-alias = Aucun alias fourni ; annulation.
cli-migrate-session-ownership-skip-owned = Ignore « {$key} » : appartient déjà à « {$existing} »
cli-migrate-session-ownership-skip-error = Ignore « {$key} » : {$error}
cli-migrate-session-ownership-summary = Terminé : {$claimed} revendiquée(s), {$skipped} ignorée(s), {$failed} échec(s).
cli-migrate-session-ownership-err-partial = {$failed} session(s) n'ont pas pu être revendiquées
cli-agent-long-about =
    Démarrer la boucle de l'agent IA.

    Lance une session de chat interactive avec le fournisseur d'IA configuré. Utilisez --message pour des requêtes ponctuelles sans entrer en mode interactif.

    Exemples :
    zeroclaw agent                              # session interactive
    zeroclaw agent -m "Résumez les logs d'aujourd'hui"  # message unique
    zeroclaw agent -p anthropic --model claude-sonnet-4-20250514
    zeroclaw agent --peripheral nucleo-f401re:/dev/ttyACM0
cli-gateway-long-about =
    Gérer le serveur gateway (webhooks, websockets).

    Démarrer, redémarrer ou inspecter la gateway HTTP/WebSocket qui accepte les événements webhook entrants et les connexions WebSocket.

    Exemples :
    zeroclaw gateway start              # démarrer la gateway
    zeroclaw gateway restart            # redémarrer la gateway
    zeroclaw gateway get-paircode       # afficher le code d'appairage
cli-acp-long-about =
    Démarrer le serveur ACP (JSON-RPC 2.0 sur stdio).

    Lance un serveur JSON-RPC 2.0 sur stdin/stdout pour l'intégration avec des IDE et des outils. Gère la session et diffuse les réponses de l'agent sous forme de notifications.

    Méthodes : initialize, session/new, session/prompt, session/stop.

    Exemples :
    zeroclaw acp                        # démarrer le serveur ACP
    zeroclaw acp --agent fable         # utiliser fable comme agent par défaut pour les nouvelles sessions
    zeroclaw acp --max-sessions 5       # limiter les sessions concurrently
cli-daemon-long-about =
    Démarrer le daemon autonome longue durée.

    Lance l'exécution Runtime complète de ZeroClaw : serveur gateway, tous les canaux configurés (Telegram, Discord, Slack, etc., moniteur de cœur et planificateur cron. C'est la méthode recommandée pour exécuter ZeroClaw en production ou comme assistant toujours actif.

    Utilisez 'zeroclaw service install' pour enregistrer le daemon en tant que service OS (systemd/launchd) pour un démarrage automatique au démarrage.

    Exemples :
    zeroclaw daemon                   # utiliser les défauts de configuration
    zeroclaw daemon -p 9090           # gateway sur le port 9090
    zeroclaw daemon --host 127.0.0.1  # uniquement localhost
cli-cron-long-about =
    Configurer et gérer les tâches planifiées.

    Programmez des tâches récurrentes, uniques ou basées sur des intervalles en utilisant des expressions cron, des horodatages RFC 3339, des durées ou des intervalles fixes.

    Les expressions cron utilisent le format standard à 5 champs : 'min heure jour mois jour_semaine'. Les fuseaux horaires sont par défaut UTC ; modifiez-les avec --tz et un nom de fuseau horaire IANA.

    Exemples :
    zeroclaw cron list
    zeroclaw cron add '0 9 * * 1-5' 'Bonjour' --agent sentinel --prompt --tz America/New_York
    zeroclaw cron add '*/30 * * * *' 'Vérifier la santé du système' --agent sentinel --prompt
    zeroclaw cron add '*/5 * * * *' 'echo ok' --agent sentinel
    zeroclaw cron add-at 2099-01-15T14:00:00Z 'Envoyer un rappel' --agent sentinel --prompt
    zeroclaw cron add-every 60000 'Ping de santé' --agent sentinel --prompt
    zeroclaw cron once 30m 'Lancer une sauvegarde dans 30 minutes' --agent sentinel --prompt
    zeroclaw cron pause IDENTIFIANT_TACHE
    zeroclaw cron update IDENTIFIANT_TACHE --expression '0 8 * * *' --tz Europe/London
cli-channel-long-about =
    Gérer les canaux de communication.

    Ajouter, supprimer, lister, envoyer et vérifier la santé des canaux qui connectent ZeroClaw aux plateformes de messagerie. Types de canaux pris en charge : telegram, discord, slack, whatsapp, matrix, imessage, email.

    Exemples :
    zeroclaw channel list
    zeroclaw channel doctor
    zeroclaw channel add telegram '{ "{" }"bot_token":"...","name":"my-bot"{ "}" }'
    zeroclaw channel remove my-bot
    zeroclaw channel bind-telegram zeroclaw_user
    zeroclaw channel send 'Alerte !' --channel-id telegram --recipient 123456789
cli-hardware-long-about =
    Découvrir et inspecter le matériel USB.

    Énumérer les dispositifs USB connectés, identifier les cartes de développement connues (STM32 Nucleo, Arduino, ESP32), et récupérer les informations de puce via probe-rs / ST-Link.

    Exemples :
    zeroclaw hardware discover
    zeroclaw hardware introspect /dev/ttyACM0
    zeroclaw hardware info --chip STM32F401RETx
cli-peripheral-long-about =
    Gérer les périphériques matériels.

    Connecter, tester et diagnostiquer les appareils via des périphériques USB (UART, I²C, SPI, etc.). Prend en charge la connexion, la désconnexion, la détection, le diagnostic d'éventail et le débogage de protocoles.

    Exemples :
    zeroclaw peripheral connect nucleo-f401re:/dev/ttyACM0
    zeroclaw peripheral disconnect nucleo-f401re
    zeroclaw peripheral detect nucleo-f401re
    zeroclaw peripheral probe nucleo-f401re
    zeroclaw peripheral trace nucleo-f401re
    zeroclaw peripheral debug nucleo-f401re
    zeroclaw peripheral connect esp32-usb-serial:/dev/ttyUSB0
    zeroclaw peripheral disconnect esp32-usb-serial
cli-memory-long-about =
    Gérer les entrées de mémoire de l'agent.

    Lister, inspecter et effacer les entrées de mémoire stockées en utilisant des stratégies par défaut. La mémoire persiste à travers les sessions et peut être organisée par catégorie, type ou clés arbitraires.

    Exemples :
    zeroclaw memory list
    zeroclaw memory get my_key
    zeroclaw memory clear

    La complétion par tabulation est automatiquement incluse dans les sous-commandes de complétion.
cli-config-long-about =
    Gérer la configuration de ZeroClaw.

    Afficher, définir ou initialiser les propriétés de la configuration par chemin ponctué. Utilisez 'schema' pour.dumping le schéma JSON complet pour le fichier de configuration.

    Les propriétés sont adressées par chemin ponctué (par ex. channels.matrix.mention-only).
    Les champs secrets (clés API, jetons) utilisent automatiquement une entrée masquée.
    Les champs énumérables offrent une sélection interactive lorsque la valeur est omise.

    Exemples :
    zeroclaw config list                                  # lister toutes les propriétés
    zeroclaw config list --secrets                        # lister uniquement les secrets
    zeroclaw config list --filter channels.matrix         # filtrer par préfixe
    zeroclaw config get channels.matrix.mention-only      # obtenir une valeur
    zeroclaw config set channels.matrix.mention-only true # définir une valeur
    zeroclaw config set channels.matrix.access-token      # secret : entrée masquée
    zeroclaw config set channels.matrix.stream-mode       # enum : sélection interactive
    zeroclaw config init channels.matrix                  # initier la section par défaut
    zeroclaw config schema                                # imprimer le schéma JSON vers stdout
    zeroclaw config schema > schema.json

    La complétion par tabulation du chemin de propriété est incluse automatiquement dans `zeroclaw completions <shell>`.
cli-update-long-about =
    Vérifie et applique les mises à jour de ZeroClaw.

    Par défaut, télécharge et installe la dernière version avec un pipeline en 6 phases : pré-validation, téléchargement, sauvegarde, validation, remplacement et test de fumée. Rollback automatique en cas d'échec.

    Utilisez --check pour uniquement vérifier les mises à jour sans installer.
    Utilisez --force pour ignorer l'invite de confirmation.
    Utilisez --version pour cibler une version spécifique au lieu de la dernière.

    Exemples :
    zeroclaw update                      # télécharger et installer la dernière version
    zeroclaw update --check              # vérifier uniquement, ne pas installer
    zeroclaw update --force              # installer sans confirmation
    zeroclaw update --version 0.6.0      # installer une version spécifique
cli-self-test-long-about =
    Exécute les tests d'auto-diagnostic pour vérifier l'installation de ZeroClaw.

    Par défaut, exécutera l'ensemble complet des tests incluant les vérifications réseau (santé du pont, mémoire aller-retour). Utilisez --quick pour ignorer les vérifications réseau afin d'obtenir une validation hors ligne plus rapide.

    Exemples :
    zeroclaw self-test             # ensemble complet de tests
    zeroclaw self-test --quick     # tests rapides uniquement (pas de réseau)
cli-skills-install-suggestion =
    Il semble que cette requête nécessite le skill `{$name}`, mais il n'est pas installé.

    Capacité correspondante : {$matched}
    Étape suivante : Exécutez `{$install_command}` pour l'installer.
cli-plugin-install-suggestion =
    Il semble que cette requête nécessite le plugin `{$name}`, mais il n'est pas installé.

    Capacité correspondante : {$matched}
    Étape suivante : Exécutez `{$install_command}` pour l'installer.
cli-completions-long-about =
    Génère les scripts de complétion de shell pour `zeroclaw`.

    Le script est imprimé dans stdout afin de pouvoir être chargé directement :

    Exemples :
    source <(zeroclaw completions bash)
    zeroclaw completions zsh > ~/.zfunc/_zeroclaw
    zeroclaw completions fish > ~/.config/fish/completions/zeroclaw.fish
cli-desktop-long-about =
    Lance l'application de bureau compagnon ZeroClaw.

    L'application compagnon est une application légère pour la barre de menu / zone de dénombrement du système qui se connecte au même pont que la CLI. Elle fournit un accès rapide au tableau de bord, à la supervision de l'état et à l'appairage des appareils.

    Utilisez --install pour ouvrir la page de téléchargement pour votre plateforme. Cela n'installe rien en soi.

    Exemples :
    zeroclaw desktop              # lancer l'application compagnon
    zeroclaw desktop --install    # ouvrir la page de téléchargement
channel-needs-quickstart-reply = Cet agent n'est pas encore entièrement configuré. L'opérateur doit exécuter Quickstart avant que je puisse répondre.
channel-whatsapp-web-feature-missing-warning = ⚠ WhatsApp Web est configuré mais la fonctionnalité 'whatsapp-web' n'est pas compilée.
channel-whatsapp-web-feature-missing-build = Compilez/exécutez avec : cargo build --features whatsapp-web
channel-whatsapp-web-feature-missing-install = Si installé dans le PATH, réinstallez avec : cargo install --path . --force --locked --features whatsapp-web
channel-whatsapp-web-feature-missing-error = Le canal WhatsApp Web nécessite la fonctionnalité 'whatsapp-web'. Activez-la avec : cargo build --features whatsapp-web (ou, si installé dans le PATH : cargo install --path . --force --locked --features whatsapp-web)
channel-wecom-ws-stream-bootstrap = Je m'en occupe, veuillez patienter.
channel-wecom-ws-stop-ack = Message en cours arrêté.
channel-wecom-ws-voice-unavailable = Je ne peux pas traiter les messages vocaux pour le moment {$emoji}
channel-wecom-ws-unsupported-message = Ce type de message n'est pas encore pris en charge.
channel-wecom-ws-welcome = Bonjour, bienvenue dans cette discussion avec moi {$emoji}
channel-wecom-ws-supplemental-message =
    {"["}Message complémentaire]
    {$extra}
channel-wecom-ws-group-allowlist-missing =
    La liste d'autorisation WeCom n'est pas configurée, donc ce bot n'accepte pas les messages de groupe.

    chatid du groupe : {$chatid}
    userid de l'expéditeur : {$userid}

    Ajoutez une entrée autorisée à {$allowed_groups_path} ou {$allowed_users_path}. Vous pouvez aussi temporairement la définir sur ["*"] pour les tests.
channel-wecom-ws-group-access-denied =
    Ce groupe n'est pas autorisé à utiliser ce bot.

    chatid du groupe : {$chatid}
    userid de l'expéditeur : {$userid}

    Demandez à un administrateur d'ajouter ce groupe à {$allowed_groups_path}, ou ajoutez votre userid à {$allowed_users_path}.
channel-wecom-ws-dm-allowlist-missing =
    La liste d'autorisation WeCom n'est pas configurée, donc ce bot n'accepte pas les messages.

    Votre userid : {$userid}

    Ajoutez une entrée autorisée à {$allowed_users_path}. Vous pouvez aussi temporairement la définir sur ["*"] pour les tests.
channel-wecom-ws-dm-access-denied =
    Vous n'êtes pas autorisé à utiliser ce bot.

    Votre userid : {$userid}

    Demandez à un administrateur d'ajouter votre userid à {$allowed_users_path}.
channel-discord-interaction-unauthorized = Vous n'êtes pas autorisé à utiliser cette commande ici.
channel-discord-interaction-malformed = Commande inconnue ou mal formée.
channel-discord-interaction-unavailable = Cette commande n'est plus disponible ou son entrée était vide.
channel-discord-component-expired = Ce bouton ou ce menu a expiré ou a déjà été utilisé.
channel-discord-approval-recorded = Votre décision a été enregistrée.
channel-discord-delivery-failure-note-one = (note : je n'ai pas pu livrer {$count} fichier.)
channel-discord-delivery-failure-note-many = (note : je n'ai pas pu livrer {$count} fichiers.)
channel-discord-command-sent = Envoyé : `{ $command }`.
command-clear-description = Effacer cette session de conversation
command-new-description = Démarrer une nouvelle session de conversation
command-stop-description = Annuler la tâche en cours
command-model-description = Afficher ou changer le modèle actuel
command-models-description = Lister les fournisseurs de modèles disponibles ou changer de fournisseur
command-config-description = Afficher la configuration actuelle
command-thinking-description = Afficher ou régler le niveau de raisonnement
channel-whatsapp-web-delivery-failure-note-one = (note : je n'ai pas pu livrer {$count} pièce jointe multimédia WhatsApp.)
channel-whatsapp-web-delivery-failure-note-many = (note : je n'ai pas pu livrer {$count} pièces jointes multimédias WhatsApp.)
channel-whatsapp-web-voice-drop-not-configured = ⚠️ Message audio ignoré : les messages audio ne peuvent pas être transcrits ici. Envoyez votre message sous forme de texte.
channel-whatsapp-web-voice-drop-too-long = ⚠️ Message audio ignoré : il dépasse la limite de { $limit_secs } s. Envoyez un enregistrement plus court ou découpez-le en plusieurs parties.
channel-whatsapp-web-voice-drop-download-failed = ⚠️ Message audio ignoré : l'enregistrement n'a pas pu être téléchargé depuis WhatsApp. Renvoyez-le.
channel-whatsapp-web-voice-drop-transcription-failed = ⚠️ Message audio ignoré : l'enregistrement n'a pas pu être transcrit. Réessayez ou envoyez votre message sous forme de texte.
channel-whatsapp-web-voice-drop-empty-transcript = ⚠️ Message audio ignoré : rien n'a pu être reconnu dans l'enregistrement. Réessayez avec un enregistrement plus clair.
channel-signal-delivery-failure-note-one = (note : je n'ai pas pu livrer {$count} fichier.)
channel-signal-delivery-failure-note-many = (note : je n'ai pas pu livrer {$count} fichiers.)
channel-line-bind-success = ✅ Appairé ! Vous pouvez maintenant discuter.
channel-line-bind-invalid-code = ❌ Code invalide. Veuillez réessayer.
channel-line-bind-rate-limited = ⏳ Trop de tentatives. Réessayez dans { $secs }s.
channel-line-bind-denied = ❌ Ce compte est bloqué par une entrée `ignore`. Demandez à l'opérateur de la supprimer, puis réessayez.
channel-line-bind-not-saved = ❌ Impossible d'enregistrer la liaison, rien n'a changé. Votre code reste valide ; demandez à l'opérateur de vérifier le fichier de configuration, puis réessayez.
channel-telegram-cmd-new-desc = Démarrer une nouvelle session de conversation
channel-telegram-cmd-clear-desc = Effacer cette session de conversation
channel-telegram-cmd-stop-desc = Annuler la tâche en cours
channel-telegram-cmd-model-desc = Afficher ou changer le modèle actuel
channel-telegram-cmd-models-desc = Lister les fournisseurs de modèles disponibles ou changer de fournisseur
channel-telegram-cmd-config-desc = Afficher la configuration actuelle
onboard-openai-auth-note =
    Authentification OpenAI :
    • Clé API — accès API standard via platform.openai.com (sk-...)
    • Abonnement Codex — utilise votre compte ChatGPT Plus/Pro (aucune clé API requise)
onboard-openai-auth-prompt = Authentification
onboard-openai-auth-api-key = Clé API
onboard-openai-auth-codex = Abonnement Codex
onboard-openai-codex-followup =
    L'authentification par abonnement Codex utilise votre compte ChatGPT.
    Exécutez `zeroclaw auth login --provider openai-codex` pour vous authentifier avant de démarrer votre agent.
cli-web-dist-dir-reason-tilde = commence par `~` qui n'est pas développé
cli-web-dist-dir-reason-dollar = contient `$` qui n'est pas développé
cli-doctor-web-dist-dir-expansion-warning = gateway.web_dist_dir = "{$path}" — {$reason} ; gateway.web_dist_dir est lu tel quel, vous devez donc développer la valeur vous-même (p. ex. un chemin absolu)
cli-doctor-codex-auth-profile-no-slot = Des identifiants OpenAI Codex sont connectés, mais aucun slot de fournisseur de modèle ne les utilise. Définissez `requires_openai_auth = true` sur un slot de fournisseur OpenAI et pointez le `model_provider` d'un agent vers celui-ci, ou exécutez `zeroclaw quickstart`.
cli-doctor-codex-auth-slot-no-profile = Les slots OpenAI {$slots} définissent `requires_openai_auth = true`, mais aucun identifiant OpenAI Codex n'est connecté. Exécutez `zeroclaw auth login --provider openai-codex`.
cli-doctor-codex-auth-ok = Les identifiants OpenAI Codex sont connectés et référencés par un slot de fournisseur de modèle.
cli-doctor-bootstrap-file-truncated-compact = [{$alias}] {$file} : sur les tours de la boucle agent et des canaux qui l'injectent, le plafond par fichier conserve {$retained} caractères sur {$total} ({$discarded} ignorés, avant le budget de tout le prompt). compact_context est activé pour cet agent et limite chaque fichier d'amorçage à {$limit} caractères. Définissez `compact_context = false` dans `[runtime_profiles.{$profile}]` ou raccourcissez le fichier.
cli-doctor-bootstrap-file-truncated-compact-no-profile = [{$alias}] {$file} : sur les tours de la boucle agent et des canaux qui l'injectent, le plafond par fichier conserve {$retained} caractères sur {$total} ({$discarded} ignorés, avant le budget de tout le prompt). compact_context est activé pour cet agent (le réglage par défaut, aucun profil d'exécution attribué) et limite chaque fichier d'amorçage à {$limit} caractères. Ajoutez un `[runtime_profiles.<name>]` avec `compact_context = false` et attribuez `runtime_profile = "<name>"` à l'agent, ou raccourcissez le fichier.
cli-doctor-bootstrap-file-truncated = [{$alias}] {$file} : sur les tours de la boucle agent et des canaux qui l'injectent, le plafond par fichier conserve {$retained} caractères sur {$total} ({$discarded} ignorés, avant le budget de tout le prompt). Chaque fichier d'amorçage est limité à {$limit} caractères ; raccourcissez le fichier.
cli-doctor-systemd-linger-enabled = persistance utilisateur systemd activée
cli-doctor-systemd-linger-disabled = persistance utilisateur systemd désactivée ; le service utilisateur peut s'arrêter après la déconnexion. Activez-la avec : loginctl enable-linger {$user}
cli-doctor-systemd-linger-unknown = impossible de vérifier la persistance utilisateur systemd avec loginctl
cli-self-test-web-dist-dir-name = web_dist_dir
cli-self-test-web-dist-dir-pass-unset = non défini (détection automatique utilisée)
cli-self-test-web-dist-dir-pass-literal = {$path} (chemin littéral)
cli-self-test-web-dist-dir-fail-expansion = AVERTISSEMENT : {$path} — {$reason} ; gateway.web_dist_dir est lu tel quel, vous devez donc développer la valeur vous-même (p. ex. un chemin absolu)
cli-self-test-gateway-not-in-build = non inclus dans cette compilation (CLI uniquement)
cli-service-systemd-linger-disabled-warning = la persistance utilisateur systemd est désactivée. Le service utilisateur ZeroClaw peut s'arrêter après la déconnexion. Activez-la avec : loginctl enable-linger {$user}
cli-peripherals-none = Aucun périphérique configuré.
cli-peripherals-add-hint = Ajoutez-en un avec : zeroclaw peripheral add <board> <path>
cli-peripherals-add-example = {"  "}Exemple : zeroclaw peripheral add nucleo-f401re <serial-path>
cli-peripherals-config-hint = Ou ajoutez à config.toml :
cli-peripherals-configured = Périphériques configurés :
cli-peripherals-already-configured = La carte {$board} à {$path} est déjà configurée.
cli-peripherals-added = {$board} ajouté à {$path}. Redémarrez le démon pour appliquer.
cli-peripherals-flash-needs-hardware = Le flash Arduino nécessite la fonctionnalité « hardware ».
cli-peripherals-unoq-needs-hardware = La configuration Uno Q nécessite la fonctionnalité « hardware ».
cli-peripherals-nucleo-needs-hardware = Le flash Nucleo nécessite la fonctionnalité « hardware ».
cli-skills-none-installed = Aucune compétence installée.
cli-skills-create-hint = {"  "}Créez-en une : mkdir -p ~/.zeroclaw/workspace/skills/my-skill
cli-skills-install-hint = {"  "}Ou installez : zeroclaw skills install <source>
cli-skills-installed-header = Compétences installées ({$count}) :
cli-skills-list-group-bundle = lot : {$alias}
cli-skills-list-group-agent = chargé par l'agent '{$alias}'
cli-skills-list-group-global = global / open-skills / plugins (pas depuis un lot)
cli-skills-agent-not-configured = l'agent '{$alias}' n'est pas configuré
cli-skills-agent-multiple-bundles = l'agent '{$alias}' a plusieurs lots de compétences ({$bundles}) ; passez --bundle pour en choisir un
cli-skills-multiple-locations-bundle = la compétence '{$name}' existe à plusieurs emplacements ({$locations}) ; passez --bundle pour en choisir un
cli-skills-multiple-locations-path = la compétence '{$name}' existe à plusieurs emplacements ({$locations}) ; passez un chemin explicite pour lever l'ambiguïté
cli-skills-tags = Étiquettes :  {$tags}
cli-skills-skipped-header = Ignorées ({$count}) :
cli-skills-skipped-reason = {"    "}Raison : {$reason}
cli-skills-skipped-scripts-hint = {"    "}Définissez `skills.allow_scripts = true` dans votre configuration zeroclaw pour l'activer.
cli-sop-none = Aucun SOP trouvé.
cli-sop-pending-none = Aucune exécution SOP en attente d'approbation.
cli-sop-pending-header = Exécutions SOP en attente d'approbation :
cli-sop-pending-row = {"  "}{$run_id} [{$sop_name}] étape {$step}/{$total}
cli-sop-status-failure-reason = Motif de l’échec : {$reason}
cli-sop-ws-invalid-approval = sop approval_response requiert run_id et une décision approve ou deny
cli-sop-ws-resolve-failed = échec de la résolution SOP : {$error}
cli-sop-ws-engine-lock-poisoned = verrou du moteur SOP empoisonné
cli-sop-ws-subsystem-disabled = sous-système SOP non activé
cli-sop-create-hint = {"  "}Créez-en un : mkdir -p <shared>/sops/my-sop
cli-sop-create-hint-2 = {"              "}puis ajoutez SOP.toml et SOP.md
cli-sop-loaded-header = SOP chargés ({$count}) :
cli-sop-none-to-validate = Aucun SOP trouvé à valider.
cli-sop-valid = ✅ {$name} — valide
cli-sop-deleted = SOP supprimé : {$name}
cli-sop-warnings = ⚠️  {$name} — {$count} avertissement(s) :
cli-sop-all-passed = Tous les SOP ont réussi la validation.
cli-sop-priority = {"  "}Priorité :      {$value}
cli-sop-execution-mode = {"  "}Mode d'exécution : {$value}
cli-sop-deterministic = {"  "}Déterministe :  {$value}
cli-sop-cooldown = {"  "}Délai :         {$value}s
cli-sop-max-concurrent = {"  "}Max simultanés : {$value}
cli-sop-admission-policy = {"  "}Admission :     {$value}
cli-sop-max-pending-approvals = {"  "}Max en attente : {$value}
cli-sop-location = {"  "}Emplacement :   {$value}
cli-sop-triggers = {"  "}Déclencheurs :
cli-sop-steps = {"  "}Étapes :
cli-sop-step-tools = Outils : {$tools}
cli-memory-reindexing = Réindexation du backend mémoire...
cli-memory-none = Aucune entrée mémoire trouvée.
cli-memory-none-at-offset = Aucune entrée à la position {$offset} (total : {$total}).
cli-memory-next-page = Utilisez --offset {$offset} pour voir la page suivante.
cli-memory-key-not-found = Aucune entrée mémoire trouvée pour la clé : {$key}
cli-memory-prefix-matched = Le préfixe « {$key} » correspond à {$n} entrées :
cli-memory-narrow-prefix = Spécifiez un préfixe plus long pour affiner la correspondance.
cli-memory-key = Clé :       {$value}
cli-memory-category = Catégorie :  {$value}
cli-memory-timestamp = Horodatage : {$value}
cli-memory-session = Session :   {$value}
cli-memory-stats-header = Statistiques mémoire :
cli-memory-backend = {"  "}Backend :  {$value}
cli-memory-total = {"  "}Total :    {$value}
cli-memory-by-category = {"  "}Par catégorie :
cli-memory-none-to-clear = Aucune entrée à effacer.
cli-memory-found-in-scope = {$count} entrées trouvées dans « {$scope} ».
cli-memory-aborted = Abandonné.
cli-memory-deleted-key = Clé supprimée : {$key}
cli-memory-key-ambiguous = La clé '{$key}' existe pour {$n} agents ; suppression refusée sans sélecteur d'agent. Rien n'a été supprimé.
cli-memory-entry-unattributed = Impossible d'effacer l'entrée mémoire '{$key}' : elle n'est attribuée à aucun agent.
cli-memory-key-hidden = La clé '{$key}' existe mais n'a aucune ligne active ; correspondance par préfixe refusée. Rien n'a été supprimé.
cli-cron-none = Aucune tâche planifiée pour l'instant.
cli-cron-usage = Utilisation :
cli-cron-jobs-header = 🕒 Tâches planifiées ({$count}) :
cli-cron-list-cmd = {"    "}cmd : {$cmd}
cli-cron-list-prompt = {"    "}invite : {$prompt}
cli-cron-added-agent = ✅ Tâche cron d'agent {$id} ajoutée
cli-cron-added = ✅ Tâche cron {$id} ajoutée
cli-cron-added-oneshot-agent = ✅ Tâche cron d'agent à exécution unique {$id} ajoutée
cli-cron-added-oneshot = ✅ Tâche cron à exécution unique {$id} ajoutée
cli-cron-added-interval-agent = ✅ Tâche cron d'agent par intervalle {$id} ajoutée
cli-cron-added-interval = ✅ Tâche cron par intervalle {$id} ajoutée
cli-cron-agent = {"  "}Agent : {$v}
cli-cron-updated = ✅ Tâche cron {$id} mise à jour
cli-cron-owner-empty = Tâche cron '{$id}' : l'alias de l'agent ne peut pas être vide
cli-cron-owner-declarative = Tâche cron '{$id}' : l'agent propriétaire d'une tâche déclarative est défini par [agents.<alias>].cron_jobs dans config.toml, pas par la base de données. Déplacez l'id entre les listes cron_jobs des agents et redémarrez le démon.
cli-cron-update-owner-forbidden = cron_update ne peut pas changer l'agent propriétaire d'une tâche. Demandez à un opérateur de la réaffecter avec `zeroclaw cron update <id> --agent <alias>`.
tool-cron-add-param-session-target = Contexte de session de l'agent : 'isolated' démarre une nouvelle session à chaque exécution ; 'main' s'exécute avec, comme contexte, la conversation depuis laquelle cette tâche est créée et y enregistre chaque exécution (conversations de canal uniquement ; créée ailleurs, une tâche 'main' s'exécute sans contexte de conversation)
tool-cron-update-param-session-target = Contexte de session de l'agent : 'isolated' repart de zéro à chaque exécution ; 'main' s'exécute avec, comme contexte, la conversation depuis laquelle la tâche a été créée et y enregistre chaque exécution, si la tâche a été créée en 'main' depuis une conversation de canal (sinon elle s'exécute sans contexte de conversation)
cli-cron-update-no-field = Au moins un des paramètres --expression, --tz, --command, --name, --allowed-tool, --uses-memory ou une option de livraison (--channel, --to, --thread, --best-effort, --no-best-effort) doit être fourni
cli-cron-removed = ✅ Tâche cron {$id} supprimée
cli-cron-paused = ⏸️  Tâche cron {$id} en pause
cli-cron-resumed = ▶️  Tâche cron {$id} reprise
cli-cron-expr = {"  "}Expr  : {$v}
cli-cron-expr2 = {"  "}Expr: {$v}
cli-cron-next = {"  "}Suivant : {$v}
cli-cron-next2 = {"  "}Suivant : {$v}
cli-cron-next3 = {"  "}Suivant  : {$v}
cli-cron-prompt = {"  "}Invite : {$v}
cli-cron-prompt3 = {"  "}Invite   : {$v}
cli-cron-cmd = {"  "}Cmd : {$v}
cli-cron-cmd3 = {"  "}Cmd      : {$v}
cli-cron-at = {"  "}À     : {$v}
cli-cron-at2 = {"  "}À   : {$v}
cli-cron-every = {"  "}Toutes(ms): {$v}
cli-cron-delivery = {"  "}Livraison : {$v}
cli-cron-delivery-disabled = désactivée (la sortie n'est envoyée nulle part)
cli-cron-runs-header = 🕒 Exécutions planifiées récentes (affichage de {$count}) :
cli-cron-runs-none = Aucune exécution planifiée pour l'instant.
cli-no-command = Aucune commande fournie.
cli-press-enter = Appuyez sur Entrée pour quitter...
cli-quickstart-title = Quickstart — créez un agent fonctionnel de bout en bout.
cli-quickstart-needs-tty = Quickstart est interactif et nécessite un terminal sur stdin et stderr. Lancez-le depuis un shell interactif, ou utilisez `zeroclaw config set <path> <value>` pour une configuration headless.
cli-quickstart-terminal-size-unknown = Quickstart n'a pas pu déterminer la taille du terminal et ne peut donc pas vérifier que la liste tient à l'écran. Lancez-le depuis un terminal qui indique ses dimensions, ou utilisez `zeroclaw config set <path> <value>` pour une configuration headless.
cli-quickstart-terminal-too-narrow = Quickstart nécessite un terminal d’au moins {$min_width} colonnes de large ; le terminal actuel en compte {$width}. Élargissez le terminal et réessayez.
cli-quickstart-terminal-too-short = Quickstart nécessite un terminal d’au moins {$min_height} lignes de haut ; le terminal actuel en compte {$height}. Agrandissez le terminal et réessayez.
cli-quickstart-terminal-resized = Le terminal est passé de {$initial_width}x{$initial_height} à {$current_width}x{$current_height} pendant que la liste Quickstart était ouverte. Rouvrez la liste pour continuer.
cli-quickstart-empty-checklist = Quickstart ne peut pas ouvrir une liste vide.
cli-quickstart-cancelled = Quickstart annulé. Rien n'a été configuré.
cli-quickstart-incomplete = {"  "}Tous les sélecteurs ne sont pas encore renseignés.
cli-quickstart-create-agent = ── Créer un agent
cli-quickstart-create-agent-locked = ── Créer un agent (verrouillé — renseignez d'abord tous les sélecteurs)
cli-quickstart-open-selector-prompt = Ouvrez un sélecteur (Entrée) ou choisissez Créer. Échap pour quitter.
cli-quickstart-use-existing = Utiliser l'existant
cli-quickstart-create-new = Créer nouveau
cli-quickstart-model-provider-prompt = Fournisseur de modèle
cli-quickstart-pick-configured-provider = Choisissez un fournisseur configuré
cli-quickstart-row-model-provider = {$glyph} Fournisseur modèle — {$summary}
cli-quickstart-row-risk-profile = {$glyph} Profil de risque   — {$summary}
cli-quickstart-row-memory = {$glyph} Mémoire            — {$summary}
cli-quickstart-row-channels = {$glyph} Canaux (0..N)     — {$summary}
cli-quickstart-row-peer-groups = {$glyph} Groupes de pairs — {$summary}
cli-quickstart-row-plugins = {$glyph} Plugins            — {$summary}
cli-quickstart-row-agent-identity = {$glyph} Identité agent   — {$summary}
cli-quickstart-summary-not-yet-chosen = pas encore choisi
cli-quickstart-summary-not-yet-visited = pas encore visité
cli-quickstart-summary-not-yet-named = pas encore nommé
cli-quickstart-summary-provider-fresh = {$name} (alias : {$alias}, modèle : {$model})
cli-quickstart-summary-use-existing = utiliser l'existant {$reference}
cli-quickstart-summary-preset-fresh = preset : {$name}
cli-quickstart-summary-channels-none = aucun (discussion uniquement via `zeroclaw agent`)
cli-quickstart-summary-agent = alias : {$alias}, prompt système : {$chars} caractères, {$files} fichier(s) de personnalité
cli-quickstart-summary-peer-groups-none = aucun — les canaux n'acceptent aucun pair
cli-quickstart-channel-remove-row = {"  "}{$reference} (supprimer)
cli-quickstart-peer-group-row = {$channel} → {$name} ({$count} pairs)
cli-quickstart-provider-local-label = {$name} (local)
cli-quickstart-provider-type-prompt = Type de fournisseur
cli-quickstart-alias-for = Alias pour {$name}
cli-quickstart-openai-auth-mode-label = Authentification
cli-quickstart-openai-auth-mode-help = Choisissez `codex` pour utiliser un profil d'authentification par abonnement ChatGPT/Codex. Si vous êtes déjà connecté avec le CLI Codex, exécutez `zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json` ; sinon exécutez `zeroclaw auth login --model-provider openai-codex`.
cli-quickstart-anthropic-auth-mode-label = Authentification
cli-quickstart-anthropic-auth-mode-help = Choisissez `api_key` pour une clé Anthropic Console, ou `setup_token` si vous exécutez `claude setup-token` pour Claude Max et collez le jeton généré.
cli-quickstart-anthropic-api-key-help = Collez une clé d'API Anthropic Console ou le jeton généré par `claude setup-token`.
cli-quickstart-auth-codex-prompt = Se connecter à OpenAI Codex avec votre compte ChatGPT maintenant ?
cli-quickstart-auth-codex-import-prompt = Connexion Codex existante trouvée (~/.codex/auth.json) — l'importer maintenant ?
cli-quickstart-auth-codex-skip-hint = {"  "}Terminez plus tard avec : zeroclaw auth login --model-provider openai-codex
cli-quickstart-auth-anthropic-prompt = Exécuter `claude setup-token` pour le fournisseur Anthropic `{$alias}` maintenant ?
cli-quickstart-auth-anthropic-token-prompt = Collez le jeton de `claude setup-token`
cli-quickstart-auth-anthropic-saved = {"  "}Jeton de configuration Claude enregistré pour anthropic.{$alias}
cli-quickstart-auth-anthropic-skip-hint = {"  "}Terminez plus tard avec : claude setup-token, puis zeroclaw config set providers.models.anthropic.{$alias}.api_key <token>
cli-quickstart-auth-failed = {"  "}La configuration de l'authentification ne s'est pas terminée : {$error}
cli-quickstart-model-field-missing-warning = AVERTISSEMENT : le schéma n'a produit aucun champ `model` pour `{$provider}` — saisie manuelle utilisée. Merci de le signaler.
cli-quickstart-model-id-for = ID de modèle pour {$name}
cli-quickstart-model-type-id = Saisir un ID de modèle…
cli-quickstart-risk-profile-prompt = Profil de risque
cli-quickstart-risk-locked-down-help = Paramètres les plus stricts. Accès au système de fichiers limité à l’espace de travail, approbation requise pour le risque moyen, commandes à haut risque bloquées même si elles sont autorisées dans la liste, sans transmission de variables d’environnement au shell.
cli-quickstart-risk-balanced-help = Configuration de confiance pour un usage quotidien sur un poste de développement personnel. Supervisée, limitée à l’espace de travail, avec les chemins sensibles bloqués et le bac à sable activé. Toutes les commandes peuvent s’exécuter sans liste d’autorisation, mais celles à haut risque restent bloquées même si elles y figurent ; définissez block_high_risk_commands = false pour les permettre sous approbation. Recommandée pour la plupart des utilisateurs.
cli-quickstart-memory-backend-prompt = Backend mémoire
cli-quickstart-add-channel = + Ajouter un canal
cli-quickstart-channels-done = Terminé (le sélecteur de canaux compte comme visité)
cli-quickstart-channels-prompt = Canaux (facultatif, 0..N)
cli-quickstart-channel-source-prompt = Source du canal
cli-quickstart-all-channels-bound = {"  "}Tous les canaux configurés sont déjà liés à un agent. Libérez-en un avec `zeroclaw config set agents.<alias>.channels ...` avant de le réutiliser ici.
cli-quickstart-pick-configured-channel = Choisir un canal configuré
cli-quickstart-channel-type-prompt = Type de canal
cli-quickstart-add-peer-group = + Ajouter un groupe de pairs
cli-quickstart-done = Terminé
cli-quickstart-peer-groups-prompt = Groupes de pairs (Entrée sur une ligne pour supprimer, + Ajouter pour créer)
cli-quickstart-channel-to-authorize-prompt = Canal à autoriser
cli-quickstart-external-peers-prompt = Pairs externes (séparés par virgules ou retours ligne, vide pour aucun)
cli-quickstart-agent-alias-prompt = Alias de l'agent
cli-quickstart-edit-system-prompt = Modifier le prompt système dans $EDITOR ? (vide pour ignorer)
cli-quickstart-personality-start-template = Commencer avec le modèle (ouvrir dans $EDITOR)
cli-quickstart-personality-start-current = Commencer avec le contenu actuel (ouvrir dans $EDITOR)
cli-quickstart-personality-start-scratch = Commencer de zéro (ouvrir dans $EDITOR)
cli-quickstart-personality-skip = Ignorer
cli-quickstart-esc-go-back = {" "}(Échap pour revenir)
cli-quickstart-esc-return-checklist = {" "}(Échap pour revenir à la liste)
cli-quickstart-personality-file-prompt = {$filename}{$position} — suite ?{$back_hint}
cli-quickstart-next-agent-command = {"  "}zeroclaw agent -a {$alias}  # discuter avec cet agent dans le terminal
cli-quickstart-fix-and-rerun = Votre configuration existante est inchangée. Corrigez ce qui suit puis relancez quickstart :
cli-quickstart-could-not-finish = quickstart n'a pas pu se terminer : {$count} problème(s) à corriger
cli-quickstart-pick-preset = Choisir un preset
cli-quickstart-pick-existing-prompt = Choisir un {$prompt} existant
cli-quickstart-pick-preset-prompt = Choisir un preset {$prompt}
cli-quickstart-step-model-provider = Fournisseur de modèle
cli-quickstart-step-risk-profile = Profil de risque
cli-quickstart-step-runtime-profile = Profil runtime
cli-quickstart-step-memory = Mémoire
cli-quickstart-step-channels = Canaux
cli-quickstart-step-peer-groups = Groupes de pairs
cli-quickstart-step-agent = Agent
cli-quickstart-error-internal-no-result = erreur interne : apply_into n'a renvoyé aucun résultat malgré l'absence d'erreurs de validation
cli-quickstart-error-completion-flag = impossible de basculer quickstart-completed : {$err}
cli-quickstart-error-persist-config = impossible de persister la configuration : {$err}
cli-quickstart-error-not-type-alias-ref = `{$reference}` n'est pas une référence `<type>.<alias>`
cli-quickstart-error-no-configured-path = aucun `{$path}` configuré
cli-quickstart-error-provider-required = le type de fournisseur, l'alias et le modèle sont requis
cli-quickstart-error-unknown-provider-type = type de fournisseur de modèle inconnu `{$provider}` — choisissez-en un dans la liste des fournisseurs
cli-quickstart-error-unknown-openai-auth-mode = mode d'authentification OpenAI inconnu `{$mode}` — choisissez `api_key` ou `codex`
cli-quickstart-error-unknown-anthropic-auth-mode = mode d'authentification Anthropic inconnu `{$mode}` — choisissez `api_key` ou `setup_token`
cli-quickstart-error-alias-exists = l'alias `{$alias}` existe déjà
cli-quickstart-error-no-profile = aucun profil `{$alias}` configuré
cli-quickstart-error-unknown-risk-preset = preset de risque inconnu `{$preset}`
cli-quickstart-error-unknown-runtime-preset = preset runtime inconnu `{$preset}`
cli-quickstart-error-channel-bound = le canal `{$reference}` est déjà lié à l'agent `{$owner}`
cli-quickstart-error-channel-required = le type de canal et l'alias sont requis
cli-quickstart-error-channel-field-not-advertised = le champ de canal `{$field}` n'est pas disponible dans Quickstart
cli-quickstart-error-channel-token-required = le jeton du bot Telegram est requis
cli-quickstart-error-channel-credentials-required = le canal `{$reference}` nécessite `{$field}`
cli-quickstart-error-matrix-auth-required = Matrix nécessite `access_token`, ou à la fois `user_id` et `password`
cli-quickstart-error-webhook-secret-required = le secret partagé du webhook est requis
cli-quickstart-error-webhook-port-conflict = le port webhook {$port} est déjà utilisé par le webhook activé `{$alias}` — chaque webhook activé doit avoir son propre port
cli-quickstart-error-peer-group-name-required = le nom du groupe de pairs est requis
cli-quickstart-error-peer-group-channel-required = la référence de canal du groupe de pairs est requise
cli-quickstart-error-peer-group-unknown-channel = le groupe de pairs `{$name}` référence un canal inconnu `{$channel}`
cli-quickstart-error-peer-group-exists = le groupe de pairs `{$name}` existe déjà
cli-quickstart-error-personality-workspace = impossible de créer le workspace de l'agent : {$err}
cli-quickstart-error-personality-filename-required = le nom de fichier est requis
cli-quickstart-error-personality-not-editable = `{$filename}` n'est pas un fichier de personnalité modifiable
cli-quickstart-error-personality-too-large = le contenu dépasse la limite de {$limit} caractères
cli-quickstart-error-personality-stage-failed = préparation de {$filename} échouée : {$err}
cli-quickstart-error-personality-write-failed = écriture de {$path} échouée : {$err}
cli-quickstart-error-agent-name-required = le nom de l'agent est requis
cli-quickstart-error-agent-exists = l'agent `{$name}` existe déjà
cli-quickstart-plugins-summary-none = aucun
cli-quickstart-plugins-summary-installed = {$name} (installé)
cli-quickstart-plugins-registry-unavailable = L'index du registre de plugins n'a pas pu être récupéré : {$error}
cli-quickstart-plugins-registry-unpopulated = Le registre public de plugins n'est pas encore alimenté. Pour utiliser un autre registre, définissez la variable d'environnement ZEROCLAW_PLUGIN_REGISTRY_URL sur l'URL de son index, puis relancez Quickstart.
cli-quickstart-plugins-registry-prompt = Registre de plugins indisponible
cli-quickstart-plugins-registry-retry = Réessayer
cli-quickstart-plugins-registry-continue = Continuer sans plugins
cli-quickstart-plugins-row-failed = Impossible d'ouvrir la liste des plugins : {$error}
cli-quickstart-plugins-section-unreadable = La section [plugins] de {$path} n'a pas pu être lue : Quickstart ne peut donc pas installer de plugins. Réparez cette section, puis relancez Quickstart pour les installer.
cli-quickstart-plugins-none-available = Le registre ne propose aucun plugin d'outil pour le moment.
cli-quickstart-plugins-select-prompt = Plugins d'outil à installer (Espace pour cocher ou décocher, Entrée pour valider, Échap pour revenir)
cli-quickstart-plugins-choice-available = {$name} {$version} : {$description}
cli-quickstart-plugins-choice-installed = {$name} {$version} (installé) : {$description}
cli-quickstart-plugins-choice-installed-other = {$name} {$version} (installé ; le registre propose {$registry_version}) : {$description}
cli-quickstart-plugins-installing = Installation des plugins sélectionnés avant la création de l'agent.
cli-quickstart-plugins-resolving = Résolution de {$name} {$version} depuis le registre de plugins...
cli-quickstart-plugins-not-available = {$name} n'est plus installé et ne figure pas dans le registre : rien n'a été installé pour lui.
cli-quickstart-plugins-no-integrity-hash = {$name} refusé : son entrée de registre n'a pas d'empreinte sha256, le téléchargement ne peut donc pas être vérifié. Rien n'a été installé.
cli-quickstart-plugins-not-a-tool = {$name} ignoré : son manifeste ne fournit aucun outil, et Quickstart n'installe que des plugins d'outil. Rien n'a été installé.
cli-quickstart-plugins-failed = {$name} n'a pas été installé : {$error}
cli-quickstart-plugins-legacy-row-refused = {$name} n'a pas été installé : son entrée de configuration se trouverait à côté de la ligne [[plugins.entries]] nommée « {$legacy} », qui est au format de clé antérieur à 1.0 (d'avant la configuration typée). Renommez cette ligne en « {$key} » dans votre fichier de configuration, enregistrez, puis relancez Quickstart.
cli-quickstart-plugins-load-check-failed = {$name} n'a pas été installé : il ne se charge pas sur cet hôte : {$error}. Pour l'installer quand même, en sachant qu'il est ignoré au démarrage, exécutez : {$command}. Cette commande ne pose aucune question sur la signature ni sur l'accès au réseau, et toute entrée de configuration qu'elle crée reçoit les destinations HTTP que déclare le manifeste.
cli-quickstart-plugins-rollback-failed = {$name} n'a pas pu être configuré : {$error}. L'annulation de son installation a aussi échoué ({$rollback_error}), il est donc toujours installé. Supprimez-le avec : {$command}
cli-quickstart-plugins-about-name = Plugin {$name} {$version}
cli-quickstart-plugins-about-author = Auteur : {$author}
cli-quickstart-plugins-about-author-claimed = Auteur (déclaré par l'éditeur, non vérifié) : {$author}
cli-quickstart-plugins-about-signature-verified = Signature : vérifiée, signée avec la clé d'éditeur de confiance {$key}
cli-quickstart-plugins-about-signature-unsigned = Signature : aucune, donc rien ne vérifie qui a publié ce plugin.
cli-quickstart-plugins-about-signature-untrusted = Signature : présente, mais sa clé d'éditeur ne figure pas dans plugins.security.trusted_publisher_keys, donc l'éditeur de ce plugin n'est pas vérifié.
cli-quickstart-plugins-about-signature-invalid = Signature : invalide. Le manifeste ne correspond pas à la signature qu'il porte, il a donc pu être modifié après sa signature.
cli-quickstart-plugins-about-description = Description : {$description}
cli-quickstart-plugins-about-capabilities = Capacités : {$list}
cli-quickstart-plugins-about-permissions = Permissions : {$list}
cli-quickstart-plugins-about-destinations = Destinations réseau déclarées : {$list}
cli-quickstart-plugins-about-none = aucune
cli-quickstart-plugins-unverified-prompt = Installer {$name} alors que rien ne vérifie qui l'a publié ?
cli-quickstart-plugins-existing-row = {$name} a déjà une entrée de configuration. Quickstart conserve son autorisation réseau et ses paramètres tels quels.
cli-quickstart-plugins-egress-prompt = Accès réseau pour {$name}
cli-quickstart-plugins-egress-grant = Accorder les destinations déclarées
cli-quickstart-plugins-egress-withhold = Installer sans accès réseau
cli-quickstart-plugins-egress-skip = Ignorer ce plugin
cli-quickstart-plugins-skipped = {$name} ignoré. Rien n'a été installé pour lui.
cli-quickstart-plugins-config-heading = Paramètres de {$name} :
cli-quickstart-plugins-config-unsupported = {$name} a des paramètres que Quickstart ne peut pas demander : {$keys}. Définissez-les plus tard avec `zeroclaw config set`.
cli-quickstart-plugins-config-required-unsupported = {$name} exige des paramètres que Quickstart ne peut pas demander : {$keys}. Aucune réponse donnée ici ne pourrait compléter ses paramètres, donc Quickstart n'en demande aucun.
cli-quickstart-plugins-config-optional-prompt = Configurer les paramètres facultatifs de {$name} ?
cli-quickstart-plugins-config-invalid = Ces paramètres ne respectent pas le schéma de {$name} : {$error}
cli-quickstart-plugins-config-defaults-prompt = Installer {$name} sans ces paramètres ? Vous pourrez les définir plus tard avec `zeroclaw config set`.
cli-quickstart-plugins-config-undeclared-prompt = Le schéma de paramètres de {$name} exige des paramètres qu'il ne déclare pas : {$keys}. Aucune entrée de configuration ne peut le respecter, donc l'outil du plugin serait inutilisable. L'installer quand même ?
cli-quickstart-plugins-config-cancelled = La configuration de {$name} a été annulée.
cli-quickstart-plugins-config-saved = Paramètres de {$name} enregistrés : {$keys}
cli-quickstart-plugins-config-save-failed = {$name} est installé, mais ses paramètres ({$keys}) n'ont pas pu être enregistrés : {$error}. Définissez chacun d'eux avec :
cli-quickstart-plugins-field-json-array = Saisissez un tableau JSON.
cli-quickstart-plugins-field-json-object = Saisissez un objet JSON.
cli-quickstart-plugins-installed = {$name} {$version} installé.
cli-quickstart-plugins-already-installed = {$name} est déjà installé. Quickstart conserve la version installée telle quelle.
cli-quickstart-plugins-kept-not-configured = {$name} reste installé, mais Quickstart n'a pas pu terminer sa configuration : {$error}
cli-quickstart-plugins-missing-row = {$name} n'a pas d'entrée de configuration, Quickstart en crée donc une. Choisissez l'accès réseau qu'elle accorde.
cli-quickstart-plugins-row-skipped = {$name} reste installé sans entrée de configuration : il n'atteint donc aucune destination réseau. Pour créer plus tard l'entrée sans accès réseau, exécutez : {$command}
cli-quickstart-plugins-grant-declared-later = Pour que {$name} atteigne ses {$count} destination(s) déclarée(s), exécutez aussi ceci après avoir créé l'entrée : {$command}
cli-quickstart-plugins-no-declared-hosts = {$name} demande un accès réseau mais ne déclare aucune destination, donc son entrée de configuration n'en accorde aucune. Pour accorder les hôtes qu'utilise votre déploiement, ajoutez-les à la fin de cette commande sous la forme d'une seule valeur séparée par des virgules : {$command}
cli-quickstart-plugins-activation-heading = L'activation des plugins active {$settings}, ce qui rend actifs :
cli-quickstart-plugins-activation-tool = plugin d'outil {$name}
cli-quickstart-plugins-activation-skill = plugin de compétence {$name}
cli-quickstart-plugins-activation-channel = canal plugin.{$alias} (paquet {$name})
cli-quickstart-plugins-activation-others = Cela active aussi des plugins ou des instances de canal que cette exécution n'a ni installés ni fini de configurer.
cli-quickstart-plugins-activation-unverified = Le répertoire des plugins n'a pas pu être lu ({$error}) : cette liste peut donc omettre des plugins qui seraient aussi activés.
cli-quickstart-plugins-activation-prompt = Activer les plugins maintenant ?
cli-quickstart-plugins-activation-declined = Les plugins restent installés mais inactifs. Activez-les plus tard avec :
cli-quickstart-plugins-activation-enabled = L'activation des plugins est active.
cli-quickstart-plugins-activation-save-failed = Impossible d'enregistrer l'activation des plugins : {$error}. Activez les plugins plus tard avec :
cli-quickstart-plugins-readiness-heading = État des plugins :
cli-quickstart-plugins-ready = {$name} : admis comme outil (entrée de configuration {$key}). Le registre d'outils l'enregistre à sa prochaine construction, sauf si son nom entre en conflit avec un outil déjà enregistré ou si sa description d'outil ne peut pas être lue.
cli-quickstart-plugins-ready-plugins-disabled = {$name} : inactif, car plugins.enabled est désactivé.
cli-quickstart-plugins-ready-auto-discover-disabled = {$name} : inactif, car plugins.auto_discover est désactivé.
cli-quickstart-plugins-ready-not-installed = {$name} : non installé.
cli-quickstart-plugins-ready-not-a-tool = {$name} : installé, mais ne fournit aucun outil.
cli-quickstart-plugins-ready-does-not-load = {$name} : installé, mais il ne se charge pas sur cet hôte, donc ZeroClaw l'ignore au démarrage. Voyez pourquoi avec : {$command}
cli-quickstart-plugins-ready-ceiling = {$name} : inactif, car la limite plugins.max_active_instances ({$max}) est atteinte.
cli-quickstart-plugins-ready-unknown = {$name} : état indisponible : {$error}
cli-quickstart-plugins-ready-rejected = {$name} : installé, mais inutilisable, car son entrée de configuration ne respecte pas le schéma de paramètres du plugin : {$error}
cli-quickstart-plugins-ready-missing-settings = {$name} : ces paramètres obligatoires ne sont pas définis : {$keys}. Définissez chacun d'eux avec :
cli-quickstart-plugins-ready-missing-nonportable = {$name} : ces paramètres obligatoires ne sont pas définis : {$keys}. Quickstart n'affiche de commandes que pour les noms de paramètres d'au plus 128 lettres ASCII, chiffres, `.`, `-` et `_`, qui peuvent être affichés et collés dans un shell sans risque. Définissez-les dans le fichier de configuration, ou avec une commande `zeroclaw config set` que vous mettez vous-même entre guillemets.
cli-quickstart-plugins-ready-undeclared-required = {$name} : son schéma de paramètres exige des paramètres qu'il ne déclare pas, donc aucune entrée de configuration ne peut le respecter tant que l'éditeur du plugin n'a pas corrigé le schéma : {$keys}.
cli-quickstart-plugins-ready-no-row = {$name} : installé, mais il n'a pas encore d'entrée de configuration : il n'a donc ni paramètres ni destinations réseau accordées. Créez l'entrée avec : {$command}
cli-quickstart-plugins-ready-legacy-row = {$name} : installé, mais son entrée de configuration est toujours la ligne [[plugins.entries]] nommée « {$legacy} », au format de clé antérieur à 1.0 (d'avant la configuration typée), que le runtime ne lit pas : le plugin n'a donc ni paramètres ni autorisation de sortie réseau. Renommez cette ligne en « {$key} » dans votre fichier de configuration, puis enregistrez.
cli-quickstart-plugins-ready-legacy-row-listed = {$name} : installé, mais son entrée de configuration est toujours la ligne [[plugins.entries]] nommée « {$legacy} », au format de clé antérieur à 1.0 (d'avant la configuration typée), que le runtime ne lit pas : le plugin n'a donc ni paramètres ni autorisation de sortie réseau. Renommez cette ligne en « {$key} » dans votre fichier de configuration, puis enregistrez. Pour voir les étapes de mise à jour, y compris toute autorisation de sortie réseau dont la ligne renommée a encore besoin, exécutez : {$command}
cli-quickstart-plugins-ready-no-entry-needed = {$name} : admis comme outil. Il n'a rien à configurer et n'a donc pas besoin d'entrée de configuration. Le registre d'outils l'enregistre à sa prochaine construction, sauf si son nom entre en conflit avec un outil déjà enregistré ou si sa description d'outil ne peut pas être lue.
cli-quickstart-plugins-readiness-unavailable = L'état des plugins est indisponible : {$error}
cli-quickstart-plugins-restart-note = Un daemon déjà en cours d'exécution conserve la configuration qu'il a chargée : les entrées de configuration, les paramètres, les autorisations de sortie réseau et les changements de l'activation des plugins écrits par cette exécution ne lui parviennent qu'après qu'il a redémarré ou rechargé sa configuration. Si l'activation des plugins était déjà en place dans cette configuration, il peut charger plus tôt un plugin nouvellement installé, la prochaine fois qu'il construit son registre d'outils (par exemple pour une nouvelle session), avec l'entrée de configuration qu'il avait chargée pour ce plugin, jamais avec une entrée écrite par cette exécution : sans entrée, le plugin n'a ni paramètres ni autorisation de sortie réseau, et une entrée plus ancienne, comme une entrée conservée d'une installation précédente, s'applique avec ses paramètres et son autorisation de sortie réseau. S'il tourne en tant que service installé, redémarrez-le avec : {$command}. `zeroclaw agent` et les autres commandes ponctuelles les prennent en compte à leur prochain lancement.
cli-quickstart-plugins-stopped = Quickstart s'est arrêté avant de créer l'agent. Les plugins installés ou configurés pendant cette exécution restent en place : {$names}.
cli-quickstart-plugins-stopped-none = Quickstart s'est arrêté avant de créer l'agent. Aucun plugin n'a été installé ni configuré.
cli-quickstart-plugins-apply-failed-state = Les plugins installés ou configurés avant l'étape de l'agent restent en place : {$names}. Relancer Quickstart ne les réinstallera pas.
cli-quickstart-plugins-apply-failed-state-activated = Les plugins installés ou configurés avant l'étape de l'agent restent en place : {$names}, et l'activation des plugins reste active. Relancer Quickstart ne les réinstallera pas.
cli-quickstart-plugins-apply-failed-activated = L'activation des plugins effectuée avant l'étape de l'agent reste active.
cli-quickstart-plugins-agent-not-created = Votre agent n'a pas été créé.
cli-quickstart-plugins-remove-heading = Pour supprimer un plugin installé pendant cette exécution, lancez :
cli-quickstart-plugins-fix-and-rerun = Corrigez ce qui suit puis relancez quickstart :
cli-no-channels-compiled = {"  "}Aucun type de canal n'est compilé dans ce binaire.
cli-quickstart-complete = Quickstart terminé. Agent `{$alias}` créé.
cli-next-steps = Étapes suivantes :
cli-agent-not-created = Votre agent n'a pas été créé — et rien n'a été modifié sur le disque.
cli-onboard-deprecated = `zeroclaw onboard` est obsolète — utilisez `zeroclaw quickstart`.
cli-otp-initialized = Secret OTP initialisé pour ZeroClaw.
cli-otp-enrollment-uri = URI d'enregistrement : {$uri}
cli-otp-received = {"  "}✓ OTP reçu
cli-secret-captured = {"  "}● Valeur capturée — appuyez sur Entrée pour enregistrer
cli-secret-received = {"  "}✓ Secret reçu
cli-secret-needs-tty = La saisie du secret nécessite un terminal pour stdin et stderr.
cli-secret-empty = La valeur ne peut pas être vide.
cli-pairing-enabled = 🔐 L'appairage de la passerelle est activé.
cli-pairing-use-code = {"  "}Utilisez ce code à usage unique pour appairer un nouvel appareil :
cli-pairing-post = {"    "}POST /pair avec l'en-tête X-Pairing-Code: {$code}
cli-pairing-restart = {"   "}Redémarrez la passerelle pour générer un nouveau code d'appairage.
cli-pairing-disabled = ⚠️  L'appairage de la passerelle est désactivé dans la configuration.
cli-pairing-fetch-failed = ❌ Échec de récupération du code d'appairage auprès de la passerelle à {$endpoint}
cli-pairing-no-code = 🔐 L'appairage de la passerelle est activé, mais aucun code d'appairage actif n'est disponible.
cli-pairing-requests-accepted = Toutes les requêtes seront acceptées sans authentification.
cli-pairing-enable-config = Pour activer l'appairage, définissez [gateway] require_pairing = true.
cli-pairing-show-only = `zeroclaw gateway get-paircode` affiche uniquement un code actif existant ; il n'en génère pas de nouveau.
cli-pairing-pair-another = Pour appairer un autre appareil, exécutez :
cli-pairing-revoke-replace = Pour révoquer les appairages existants et générer un code de remplacement, exécutez :
cli-pairing-new-code-unavailable = La passerelle n'a pas généré de nouveau code d'appairage. Un code est peut-être déjà en attente ou une réinitialisation de l'appairage est nécessaire.
cli-pairing-retry-or-rotate = Réessayez bientôt, ou révoquez les appairages existants et générez un code de remplacement :
cli-pairing-rotate-no-code = La demande de rotation s'est terminée sans renvoyer de code de remplacement.
cli-pairing-check-enabled = Vérifiez que l'appairage est activé, puis demandez un code pour un nouvel appareil :
cli-pairing-inspect = Pour inspecter la passerelle en cours d'exécution :
cli-gateway-running-q = {"   "}La passerelle est-elle en cours d'exécution ? Démarrez-la avec :
cli-status-title = 🦀 État de ZeroClaw
cli-security-status-title = État de sécurité ZeroClaw
cli-security-status-source = Source :      {$v}
cli-security-status-agent = Agent :       {$v}
cli-security-status-agent-enabled = Agent activé : {$enabled}
cli-security-status-risk-profile = Profil de risque : {$v}
cli-security-status-autonomy = Autonomie :   {$v}
cli-security-status-approvals = Approbations :  approbation requise pour risque moyen : {$medium}, commandes à haut risque bloquées : {$high}
cli-security-status-sandbox = Bac à sable :    demandé {$requested}, actif {$active} ({$description})
cli-security-status-sandbox-description-docker-runtime = Isolation du conteneur du runtime Docker (runtime.kind = "docker"; aucun wrapper de sandbox supplémentaire)
cli-security-status-workspace = Espace de travail :  {$dir} ; espace de travail uniquement : {$workspace_only} ; racines lecture-écriture : {$read_write_roots} ; racines lecture seule : {$read_only_roots} ; racines écriture seule : {$write_only_roots} ; transmission env : {$env_passthrough}
cli-security-status-credentials = Identifiants : chiffrement : {$encryption} ; secrets définis : {$secrets_set}/{$secrets_total} ; champs classifiés : {$classified_total} ; classes : {$classification_summary}
cli-security-status-credentials-classes-none = aucune
cli-security-status-gateway = Passerelle :    {$host}:{$port} ; appairage requis : {$pairing} ; liaison publique : {$public_bind} ; TLS : {$tls}
cli-security-status-warnings = Avertissements :   {$v}
cli-security-status-warnings-none = Avertissements :   aucun
cli-security-status-warning-agent-disabled = l'agent est désactivé
cli-security-status-warning-sandbox-disabled = le bac à sable est désactivé pour ce profil de risque d'agent
cli-security-status-warning-optional-sandbox-disabled-docker-runtime = l’isolation supplémentaire de l’OS est désactivée ; le confinement du runtime Docker reste actif
cli-security-status-warning-sandbox-none = le bac à sable actif est uniquement au niveau applicatif
cli-security-status-warning-sandbox-fallback = le backend de bac à sable demandé `{$requested}` a basculé vers `{$active}`
cli-security-status-warning-workspace-not-restricted = la politique de système de fichiers limitée à l'espace de travail est désactivée
cli-security-status-warning-shell-env-passthrough = {$count} variable(s) d'environnement shell sont transmises
cli-security-status-warning-secrets-unencrypted = le chiffrement des secrets de config est désactivé
cli-security-status-warning-credential-follow-up = certaines surfaces de config ayant la forme d'identifiants nécessitent encore un suivi
cli-security-status-warning-pairing-disabled = l'appairage de la passerelle n'est pas requis
cli-security-status-warning-public-bind-no-tls = la passerelle autorise une liaison publique sans TLS activé
cli-status-provider-none = 🤖 ModelProvider :      (aucun configuré)
cli-status-agents-none = 🛡️  Agents :        (aucun configuré)
cli-status-service-running = 🟢 Service :       en cours d'exécution
cli-status-service-stopped = 🔴 Service :       arrêté
cli-status-channels = Canaux :
cli-status-cli-always = {"  "}CLI :      ✅ toujours
cli-status-peripherals = Périphériques :
cli-desktop-download = Ouverture de la page de téléchargement de l'application compagnon ZeroClaw :
cli-desktop-homebrew = Ou installez via Homebrew (bientôt disponible) :
cli-desktop-linux-pkg = {"  "}La page propose des fichiers .deb et .AppImage selon l'architecture.
cli-desktop-launching = Lancement de l'application compagnon ZeroClaw...
cli-status-version = Version :     {$v}
cli-status-workspace = Espace de travail :   {$v}
cli-status-config = Config :      {$v}
cli-status-provider-indent = {"   "}ModelProvider :      {$family}.{$alias}
cli-status-provider = 🤖 ModelProvider :      {$family}.{$alias}
cli-status-model = {"   "}Modèle :         {$model}
cli-status-observability = 📊 Observabilité :  {$v}
cli-status-trace-storage = 🧾 Stockage des traces :  {$mode} ({$path})
cli-status-agents = 🛡️  Agents :        {$v}
cli-status-agent-risk-profile = {$alias}={$level}
cli-status-agent-no-risk-profile-summary = {$alias}=<aucun risk_profile>
cli-status-runtime = ⚙️  Runtime :       {$v}
cli-status-web-ui-found = 🌐 Web UI :        TROUVÉ ({$path})
cli-status-web-ui-missing = 🌐 Web UI :        MANQUANT
cli-status-heartbeat = 💓 Battement de cœur :      {$v}
cli-status-heartbeat-every-minutes = toutes les {$minutes}min
cli-status-memory = 🧠 Mémoire :         {$backend} (sauvegarde auto : {$auto_save})
cli-status-memory-invalid = invalide (voir memory.backend)
cli-status-security-noprofile = Sécurité ({$alias}) : <aucun risk_profile>
cli-status-security = Sécurité ({$alias}) :
cli-status-workspace-only = {"  "}Espace de travail uniquement :    {$v}
cli-status-allowed-roots = {"  "}Racines autorisées :     {$v}
cli-status-allowed-commands = {"  "}Commandes autorisées :  {$v}
cli-status-max-actions = {"  "}Actions max/heure :  {$v}
cli-status-cost-tracking = {"  "}Suivi des coûts :     {$v}
cli-status-max-cost-day = {"  "}Coût max/jour :      ${$v}
cli-status-max-cost-month = {"  "}Coût max/mois :    ${$v}
cli-status-spent-today = {"  "}Dépensé aujourd'hui :       {$spent} $ / {$limit} $
cli-status-spent-month = {"  "}Dépensé ce mois-ci :  {$spent} $ / {$limit} $
cli-status-otp = {"  "}OTP activé :       {$v}
cli-status-estop = {"  "}Arrêt d'urgence activé :    {$v} (non appliqué)
cli-status-peripherals-enabled = {"  "}Activé :   {$v}
cli-status-boards = {"  "}Cartes :    {$v}
cli-status-word-enabled = activé
cli-status-word-disabled = désactivé
cli-status-word-yes = oui
cli-status-word-no = non
cli-status-word-on = activé
cli-status-word-off = désactivé
cli-status-word-none = (aucun)
cli-status-word-configured = configuré
cli-status-word-not-configured = non configuré
cli-status-channel-configured = ✅ {$status}
cli-status-channel-not-configured = ❌ {$status}
cli-status-channel-not-compiled = 🚫 configuré, non compilé
cli-desktop-not-installed = L'application compagnon ZeroClaw n'est pas installée.
cli-desktop-blurb1 = L'application compagnon est une application légère de barre de menus qui
cli-desktop-blurb2 = se connecte à la même passerelle que la CLI.
cli-config-all-configured = Toutes les sections sont déjà configurées.
cli-config-initialized-sections = {$count} section(s) initialisée(s) avec les valeurs par défaut :
cli-config-schema-current = La configuration est déjà à la version actuelle du schéma.
cli-config-applied-ops = {$count} opération(s) appliquée(s) :
cli-plugins-none = Aucun plugin installé.
cli-plugins-installed = Plugins installés :
cli-plugin-search-none = Aucun plugin ne correspond à '{$query}'.
cli-plugin-search-results = Plugins correspondant à '{$query}' ({$count}) :
cli-plugin-search-result = {$name} v{$version} — {$description}
cli-plugin-no-description = (aucune description)
cli-plugin-install-resolving = Résolution de '{$source}' depuis le registre de plugins...
cli-plugin-installed-from = Plugin installé depuis {$source}
cli-plugin-installed-name-version = Plugin {$name} v{$version} installé
cli-plugin-config-entry-seeded = [[plugins.entries]] initialisé pour '{$name}'. Définissez les valeurs de configuration du plugin avec `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-config-entry-key = Clé de configuration ({$capability}) : {$key}
cli-plugin-config-entry-key-channel = Clé de configuration (canal plugin.{$alias}) : {$key}
cli-plugin-config-entry-seed-skipped = avertissement : initialisation de l'entrée de configuration ignorée pour '{$name}' : la section [plugins] sur disque est mal formée. Réparez-la, ajoutez un bloc [[plugins.entries]] avec `name = "{$name}"`, puis définissez les valeurs avec `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-egress-seeded = Sortie réseau accordée à « {$name} » d'après la déclaration de son manifeste ({$count} destination(s)) :
cli-plugin-egress-destination = → {$host}
cli-plugin-egress-edit-command = Modifiez cette autorisation plus tard avec : {$command}
cli-plugin-egress-withheld = L'accès réseau de « {$name} » n'a pas été accordé : son entrée de configuration n'accorde aucune destination. Accordez plus tard les {$count} destination(s) déclarée(s) avec : {$command}
cli-plugin-egress-declared-not-granted = Le plugin « {$name} » déclare {$count} destination(s) que son entrée de configuration existante n'accorde pas :
cli-plugin-egress-added = + {$host}
cli-plugin-egress-apply-command = Accordez-les délibérément avec : {$command}
cli-plugin-egress-granted-not-declared = Le plugin « {$name} » accorde {$count} destination(s) que son manifeste ne déclare plus (conservées) :
cli-plugin-egress-removed = - {$host}
cli-plugin-egress-never-extended = L'autorisation de sortie existante pour « {$name} » n'a PAS été modifiée : installer un paquet n'étend jamais la liste d'autorisation d'une entrée.
cli-plugin-egress-inherited = Le plugin « {$name} » ne déclare aucune sortie, mais son entrée de configuration existante accorde toujours {$grants}. Le paquet installé hérite de cette autorisation ; modifiez-la ou supprimez-la sous plugins.entries.{$key}.
cli-plugin-egress-gap = {$name} : déclare {$hosts}, que son entrée de configuration n'accorde pas — les requêtes vers ces destinations sont refusées. Accordez avec : {$command}
cli-plugin-egress-gap-legacy = {$name} : déclare {$hosts}, que son entrée de configuration n'accorde pas — les requêtes vers ces destinations sont refusées. Sa ligne de configuration utilise encore le format de clé antérieur à 1.0 : migrez la ligne avant d'accorder.
cli-plugin-egress-migrate-step = 1) migrez la ligne : renommez la ligne [[plugins.entries]] nommée « {$legacy} » en « {$key} » dans votre fichier de configuration, puis enregistrez. `zeroclaw plugin info {$name}` affiche cette clé.
cli-plugin-egress-grant-step = 2) accordez : {$command}
cli-plugin-egress-legacy-inert = {$name} : sa ligne de configuration utilise encore le format de clé antérieur à 1.0, que le runtime ne lit pas — son autorisation de sortie n'est pas en vigueur et les requêtes sont refusées. Renommez la ligne [[plugins.entries]] nommée « {$legacy} » en « {$key} » dans votre fichier de configuration, puis enregistrez. `zeroclaw plugin info {$name}` affiche cette clé.
cli-plugin-egress-invalid-grant = {$name} : le runtime rejette son autorisation de sortie ({$reason}) — chaque requête est refusée tant que ce n'est pas corrigé. Remplacez l'autorisation par : {$command}
cli-plugin-egress-invalid-grant-legacy = {$name} : le runtime rejette son autorisation de sortie ({$reason}) — chaque requête est refusée tant que ce n'est pas corrigé. Sa ligne de configuration utilise encore le format de clé antérieur à 1.0 : migrez la ligne, puis remplacez l'autorisation.
cli-plugin-egress-repair-incomplete = {$name} : après la commande affichée, le runtime rejetterait encore l'autorisation ({$reason}). Corrigez `plugins.entries.{$key}.egress_allow_private` pour qu'il corresponde aux hôtes autorisés, ou supprimez l'exception.
cli-plugin-egress-deployment-rejected = Le runtime rejette toutes les politiques de sortie des plugins de ce déploiement ({$reason}) : aucune autorisation ne peut prendre effet tant que ce n'est pas corrigé. Vérifiez `security.nat64_prefixes` et `plugins.limits.max_connections_per_instance`.
cli-plugin-install-verify-failed = échec de l'installation : '{$name}' ne se charge pas sur cet hôte : {$error} — recompilez le plugin avec le WIT de cet hôte (voir wit/v0), ou utilisez --no-verify pour l'installer quand même.
cli-plugin-install-verify-bypassed = note : la vérification de chargement à l'installation de '{$name}' est ignorée (--no-verify) ; s'il ne se charge pas sur cet hôte, il sera ignoré au démarrage
cli-plugin-install-unadmitted-package = échec de l'installation : '{$name}' existe déjà dans le répertoire des plugins mais n'est pas un paquet installé, et l'installation ne l'écrase jamais. S'il provient d'une installation interrompue, supprimez-le avec `zeroclaw plugin remove {$name}`, puis relancez l'installation.
cli-plugin-remove-unadmitted-package = `zeroclaw plugin remove` a laissé '{$name}' en place : {$reason}. La commande ne supprime un répertoire que l'hôte n'a pas chargé que s'il est vide, ou s'il ne contient que ce qu'une installation écrit et que l'admission rejette son propre contenu et non sa signature ; supprimez '{$name}' à la main s'il doit disparaître.
cli-plugin-install-retained = L'installation n'a pas pu publier le paquet et a conservé la copie préparée dans {$path} : {$reason}. Libérez le nom occupé ou corrigez l'erreur du système de fichiers, puis relancez l'installation.
cli-plugin-install-move-unsupported = L'installation a besoin d'un renommage qui refuse une destination existante, et cette plateforme ou ce système de fichiers n'en a pas ({$reason}). Rien n'a été installé et aucune copie préparée n'a été conservée. Cette version refuse ce déplacement sous FreeBSD et les autres systèmes Unix hors Linux, Android et macOS. Linux avant 3.15 et les montages NFS sans prise en charge du non-remplacement ne l'offrent pas non plus ; choisissez un répertoire de plugins sur un système de fichiers compatible avec les déplacements atomiques sans remplacement.
cli-plugin-install-move-unsupported-cleanup = L'installation ne peut pas publier le paquet en toute sécurité sur cette plateforme ou ce système de fichiers ({$reason}). Rien n'a été installé. Le nettoyage de sa transaction non publiée n'a pas pu être confirmé à l'emplacement {$path}. Corrigez la prise en charge du déplacement sans remplacement et résolvez cet échec de nettoyage avant de tenter une autre installation.
cli-plugin-recovery-retained = La récupération a conservé des fichiers dans {$path} : {$reason}. Libérez la destination occupée ou corrigez l'erreur du système de fichiers, puis relancez plugin remove.
cli-plugin-staging-retained = Le répertoire de préparation {$path} a été conservé, car son abandon n'a pas pu être prouvé. Le paquet récupéré peut être réinstallé avec un nouveau répertoire de préparation.
cli-plugin-namespace-changed = Opération sur le plugin refusée, car la propriété du système de fichiers a changé : {$reason}. Inspectez le répertoire des plugins avant de réessayer.
cli-plugin-list-entry-loads = {$name} v{$version} — {$description} [se charge]
cli-plugin-list-entry-failed = {$name} v{$version} — {$description} [ne se charge pas : {$error}]
cli-plugin-list-entry-no-component = {$name} v{$version} — {$description} [aucun composant à charger]
cli-plugin-list-entry-signature-refused = {$name} v{$version} — {$description} [non chargé : {$error}]
cli-config-section-degraded = avertissement : la section de configuration `{$section}` dans {$path} est mal formée et a été réinitialisée aux valeurs par défaut pour cette exécution. Les valeurs de cette section NE sont PAS appliquées. Exécutez `zeroclaw config migrate` pour voir l'erreur d'analyse, puis réparez le fichier.
cli-config-migration-assumed-v1 = avertissement : {$path} n’a pas de `schema_version`, il a donc été lu comme schéma V1 et migré à partir de là. La migration V1 restructure les sections écrites pour une version plus récente : les entrées de fournisseurs peuvent se retrouver imbriquées d’un niveau de trop, et les sections de canaux sont fusionnées dans un alias `default`. Si ce fichier a été écrit pour un ZeroClaw plus récent, ajoutez `schema_version` en tête avec la version pour laquelle il a été écrit (restaurez d’abord la copie `.backup` si `zeroclaw config migrate` l’a déjà réécrit).
cli-config-retired-key-removed = avertissement : la clé de configuration obsolète `{$key}` a été supprimée de {$path} : {$reason}
cli-config-capped-key-lowered = avertissement : la clé de configuration `{$key}` de {$path} a été ramenée à son maximum : {$reason}
cli-config-capped-reason-pairing-code-ttl = un code d’appairage reste utilisable 600 secondes (10 minutes) au plus
cli-config-retired-reason-nevis = l’intégration Nevis IAM a été supprimée ; configurez plutôt `[oidc.<alias>]` avec `[users]` et `[permission_profiles]`
cli-config-retired-reason-agent-tunable = les réglages d’exécution définis dans l’agent ne sont plus lus ; les profils d’exécution font foi, définissez donc cette clé dans le `[runtime_profiles.<profile>]` de l’agent
cli-config-retired-reason-summary-model = l’ancien identifiant de modèle seul n’avait pas de fournisseur et n’était jamais lu ; `summary_provider` l’a remplacé (la compression du contexte elle-même n’est pas encore implémentée dans le runtime)
cli-config-retired-reason-node-transport = l’ancien transport de nœuds HMAC a été supprimé
cli-config-retired-reason-wati = la prise en charge de WATI a été supprimée ; passez à `[channels.whatsapp.<alias>]` avec la Cloud API ou WhatsApp Web, puis révoquez le jeton d’API WATI inutilisé
cli-config-retired-reason-irc = le canal IRC intégré est désormais le plugin `irc` ; exécutez `zeroclaw plugin install irc` et `zeroclaw plugin bind irc --channel-alias <alias>`, renseignez de nouveau sa configuration et ses mots de passe, puis remplacez `irc.<alias>` par `plugin.<alias>` dans les canaux des agents et les groupes de pairs
cli-config-retired-reason-twitch = le canal Twitch intégré est désormais le plugin `twitch` ; exécutez `zeroclaw plugin install twitch` et `zeroclaw plugin bind twitch --channel-alias <alias> --egress declared`, renseignez de nouveau sa configuration et son jeton OAuth, puis remplacez `twitch.<alias>` par `plugin.<alias>` dans les canaux des agents et les groupes de pairs
cli-config-retired-reason-voice-duplex = le protocole expérimental de voix en duplex sur WebSocket a été supprimé ; aucune version publiée ne traitait ses événements
cli-config-retired-reason-twitter = une section `[twitter]` de premier niveau n’est pas lue ; configurez le canal Twitter sous la forme `[channels.twitter.<alias>]`
cli-config-retired-reason-reddit = une section `[reddit]` de premier niveau n’est pas lue ; configurez le canal Reddit sous la forme `[channels.reddit.<alias>]`
cli-config-retired-reason-notion = une table `[channels.notion]` n’est pas lue ; Notion se configure dans la section `[notion]` de premier niveau, dont la surveillance de base de données est le canal `notion`
cli-config-retired-reason-pairing-code-length = le tableau de bord n’a plus sa propre longueur de code d’appairage ; `length` de `[gateway.pairing_code]` la fixe pour toutes les surfaces d’appairage
cli-config-retired-reason-swarms = les swarms ont été supprimés en V3
cli-config-retired-reason-global-fallback = les listes de repli globales ont été supprimées en V3 ; définissez plutôt `fallback` sur chaque `[providers.models.<type>.<alias>]`
cli-config-retired-reason-tts-default = il n’y a pas de fournisseur TTS global par défaut ; définissez plutôt `tts_provider` sur chaque `[agents.<alias>]`
cli-config-retired-reason-global-transcription = il n’y a pas de fournisseur de transcription global par défaut ; définissez plutôt `transcription_provider` sur chaque `[agents.<alias>]`
cli-config-retired-reason-identity = l’identité se définit par agent ; déplacez-la vers `[agents.<alias>.identity]`
cli-config-retired-reason-pairing-max-pending = la passerelle ne garde qu’un seul code d’appairage en attente à la fois, et émettre un nouveau code annule le précédent
cli-config-retired-value-replaced = avertissement : la valeur obsolète de la clé de configuration `{$key}` de {$path} a été remplacée par `{$replacement}` : {$reason}
cli-config-retired-reason-lucid = le backend mémoire Lucid a été supprimé ; ses mémoires se trouvent déjà dans le stockage SQLite que lit `memory.backend = "sqlite"`
cli-config-retired-reason-lucid-backend = le backend mémoire Lucid a été supprimé ; il enregistrait chaque mémoire dans le stockage SQLite que lit `sqlite`, donc toutes sont conservées, et seuls les résultats de rappel issus de l’index Lucid externe n’apparaissent plus
cli-config-migration-inferred-v3 = avertissement : {$path} n’a pas de `schema_version`, mais ses sections sont au format V3 ; il a donc été lu comme schéma V3 et migré à partir de là. Exécutez `zeroclaw config migrate` pour écrire le `schema_version` actuel dans le fichier.
cli-config-env-override-retired = avertissement : `{$variable}` a été ignorée, car elle définit une clé de configuration obsolète : {$reason}
cli-config-migration-pending = avertissement : ces modifications ne s’appliquent qu’à cette exécution. Lancez `zeroclaw config migrate` pour les écrire dans {$path}.
cli-plugin-removed = Plugin « {$name} » supprimé.
cli-plugin-removed-grant-kept = Son entrée de configuration « {$key} » est conservée, avec son autorisation de sortie ({$grants}) : un paquet installé plus tard sous le nom « {$name} » en hérite. Supprimez la ligne [[plugins.entries]] nommée « {$key} » pour retirer l'autorisation.
cli-plugin-removed-binding-kept = La liaison de canal plugin.{$alias} désigne toujours « {$name} ». Elle reste inactive jusqu'à ce qu'un paquet de ce nom soit réinstallé ; supprimez la table {$table} pour la retirer.
cli-plugin-removed-channel-grant-kept = L'entrée de configuration « {$key} » de plugin.{$alias} est conservée, avec son autorisation de sortie ({$grants}) : un paquet installé plus tard sous le nom « {$name} » et lié à cet alias en hérite. Supprimez la ligne [[plugins.entries]] nommée « {$key} » pour retirer l'autorisation.
cli-plugin-channel-bound = Instance de canal plugin.{$alias} liée au paquet « {$name} ».
cli-plugin-channel-binding-kept = L'instance de canal plugin.{$alias} est déjà liée à « {$name} » ; la liaison n'a pas été modifiée.
cli-plugin-channel-not-provided = Le paquet « {$name} » ne fournit pas de canal ; il ne peut donc pas être lié à plugin.{$alias}.
cli-plugin-channel-invalid-alias = « {$alias} » n'est pas un alias de canal valide : {$reason}
cli-plugin-channel-alias-owned = L'alias de canal plugin.{$alias} est lié au paquet « {$owner} », et non à « {$name} ». Choisissez un autre alias, ou supprimez d'abord la table [channels.plugin.{$alias}].
cli-plugin-channel-config-degraded = Liaison de plugin.{$alias} refusée : la section [{$section}] sur le disque est mal formée et n'a pas été chargée. Réparez-la puis réessayez.
cli-plugin-channel-egress-decision-required = Le paquet « {$name} » déclare {$count} destination(s) pour plugin.{$alias} : {$hosts}. Relancez avec `--egress declared` pour les accorder, ou avec `--egress none` pour lier sans accès au réseau.
cli-plugin-channel-egress-withheld = Aucune sortie réseau n'a été accordée à plugin.{$alias} (--egress none). Son manifeste déclare {$hosts}. Accordez-les plus tard avec : {$command}
cli-plugin-channel-egress-nothing-declared = Le paquet « {$name} » ne déclare aucune destination. Pour accorder à plugin.{$alias} les hôtes qu'utilise votre déploiement, ajoutez-les à la fin de cette commande sous la forme d'une seule valeur séparée par des virgules : {$command}
cli-plugin-channel-egress-flag-ignored = --egress n'a pas été appliqué : l'entrée de configuration de plugin.{$alias} existe déjà, et cette commande n'étend jamais une autorisation existante.
cli-plugin-channel-permissions = plugin.{$alias} détient les permissions demandées par son manifeste : {$permissions}
cli-plugin-channel-permissions-none = plugin.{$alias} ne demande aucune permission.
cli-plugin-channel-row-missing = plugin.{$alias} n'a pas encore d'entrée de configuration ; sa configuration ne peut donc pas être définie. Créez-la avec : {$command}
cli-plugin-channel-row-missing-declared = plugin.{$alias} n'a pas encore d'entrée de configuration ; sa configuration ne peut donc pas être définie, et son manifeste déclare {$hosts}. Créez l'entrée avec l'une des commandes ci-dessous : `--egress none` la crée sans accès au réseau, et `--egress declared` les accorde.
cli-plugin-channel-row-missing-invalid-alias = plugin.{$alias} n'a pas encore d'entrée de configuration, et `plugin bind` ne peut pas en créer une, car la grammaire des alias de la configuration rejette cet alias ({$reason}). Renommez la table {$table} avec un alias valide, puis liez cet alias.
cli-plugin-channel-alias-unkeyed = La liaison de canal plugin.{$alias} du paquet « {$name} » est ignorée : aucune instance de plugin ne peut être nommée par cet alias ({$reason}). Renommez ou supprimez la table {$table}.
cli-plugin-channel-required-config = Configuration requise pour plugin.{$alias} ({$count} clé(s)) :
cli-plugin-channel-required-key-set = {$key} : définie
cli-plugin-channel-required-key-missing = {$key} : manquante. Définissez-la avec : {$command}
cli-plugin-channel-required-secret-missing = {$key} : manquante (secret ; la commande la demande sans l'afficher). Définissez-la avec : {$command}
cli-plugin-channel-required-key-unaddressable = {$key} : manquante. Aucune commande n'est affichée pour un nom de propriété hors de la grammaire portable des clés ; définissez-le dans la ligne [[plugins.entries]] nommée « {$row} » du fichier de configuration.
cli-plugin-channel-config-invalid = La configuration de plugin.{$alias} n'est pas encore valide : {$error}
cli-plugin-channel-retained-row = Les valeurs refusées se trouvent dans la ligne [[plugins.entries]] nommée « {$key} ». Le paquet installé ne déclare aucune configuration ; supprimez donc cette ligne du fichier de configuration pour lever le refus de plugin.{$alias}.
cli-plugin-channel-retained-values = Les valeurs refusées se trouvent dans la table `config` de la ligne [[plugins.entries]] nommée « {$key} ». Le paquet installé ne déclare aucune configuration ; supprimez donc ces valeurs du fichier de configuration pour lever le refus de plugin.{$alias}, et conservez la ligne : elle contient l'autorisation de sortie de l'instance.
cli-plugin-channel-config-valid = La configuration de plugin.{$alias} est valide selon le schéma du paquet.
cli-plugin-channel-activation-ready = Le plan d'activation admet plugin.{$alias} : il démarre au prochain démarrage ou rechargement du daemon si son composant se charge.
cli-plugin-channel-activation-plugins-disabled = plugin.{$alias} ne sera pas activé : plugins.enabled vaut false. Activez le système de plugins avec : {$command}
cli-plugin-channel-activation-binding-disabled = plugin.{$alias} ne sera pas activé : sa liaison est désactivée. Activez-la avec : {$command}
cli-plugin-channel-activation-binding-disabled-manual = plugin.{$alias} ne sera pas activé : sa liaison est désactivée. Définissez `enabled = true` à la main dans la table {$table} du fichier de configuration. Aucune commande n'est affichée pour un alias hors de la grammaire des alias de la configuration ; pour un alias contenant un point, `config set` créerait une autre liaison.
cli-plugin-channel-activation-no-owner = plugin.{$alias} ne sera pas activé : aucun agent activé ne liste plugin.{$alias} dans ses canaux. Ajoutez plugin.{$alias} à la liste `channels` d'un agent activé (agents.<agent>.channels).
cli-plugin-channel-activation-over-ceiling = plugin.{$alias} ne sera pas activé : plugins.max_active_instances ne lui laisse aucune place.
cli-plugin-channel-activation-package-missing = plugin.{$alias} ne sera pas activé : le paquet « {$name} » n'est pas installé.
cli-plugin-channel-activation-not-a-channel = plugin.{$alias} ne sera pas activé : le paquet « {$name} » ne fournit pas de canal.
cli-plugin-channel-activation-plan-failed = plugin.{$alias} ne sera pas activé : le runtime ne peut pas construire son plan d'activation des plugins ({$error}).
cli-plugin-channel-restart-note = Un daemon en cours d'exécution prend en compte plugin.{$alias} après un redémarrage ou un rechargement.
cli-plugin-channel-bind-hint = Le paquet « {$name} » fournit un canal. Pour lier une instance, remplacez ALIAS par l'alias de votre choix et exécutez : {$command}
cli-plugin-channel-bind-hint-egress = Le paquet « {$name} » fournit un canal, et son manifeste déclare {$hosts}. Pour lier une instance, remplacez ALIAS par l'alias de votre choix et exécutez l'une des commandes ci-dessous : `--egress none` lie sans accès au réseau, et `--egress declared` accorde ces destinations.
cli-plugin-not-found = Plugin « {$name} » introuvable.
cli-plugin-legacy-detected = Remarque : les plugins situés à un emplacement hérité ({$path}) ne sont pas chargés par l'agent. Exécutez `zeroclaw plugin migrate` pour les déplacer vers {$target}.
cli-plugin-migrated = {$count} plugin(s) déplacé(s) de {$path} vers {$target}.
cli-plugin-migrate-skipped = {$name} ignoré depuis {$path} : un paquet nommé {$name} existe déjà dans {$target}.
cli-plugin-migrate-none = Rien à migrer.
cli-plugin-install-already-installed = échec de l'installation : '{$name}' est déjà installé, et l'installation ne remplace jamais un paquet. Mettez-le à jour avec : {$command}
cli-plugin-list-displaced = Remarque : une mise à jour interrompue a laissé '{$name}' déplacé, il n'est donc pas chargé. Exécutez `{$command}` pour le remettre en place et le mettre à jour depuis le registre, ou `{$local}` pour le remettre en place et le mettre à jour depuis un répertoire de paquet.
cli-plugin-update-about = Remplacer des plugins installés par une autre version du registre ou par un répertoire de paquet local
cli-plugin-update-usage-from = --from accepte exactement un nom de plugin, sans version : c'est le répertoire du paquet qui fixe la version.
cli-plugin-update-usage-allow = --allow et --allow-token s'appliquent à exactement un plugin : nommez ce plugin seul, épinglé à la version que vous approuvez.
cli-plugin-update-usage-allow-item = '{$item}' n'est pas un élément de --allow ni de --allow-token : utilisez permission:<name>, capability:<name>, provides:<id> ou publisher:<key>.
cli-plugin-update-checking = Recherche de mises à jour dans le registre de plugins...
cli-plugin-update-restored = '{$name}' {$version} a été remis en place ; une mise à jour interrompue l'avait laissé déplacé.
cli-plugin-update-updated = '{$name}' mis à jour de {$from} vers {$to}.
cli-plugin-update-downgraded = '{$name}' {$from} remplacé par {$to}, une version antérieure à celle qui était installée.
cli-plugin-update-reinstalled = '{$name}' {$version} réinstallé.
cli-plugin-update-up-to-date = '{$name}' est à jour ({$version}).
cli-plugin-update-not-listed = '{$name}' ignoré : le registre ne le répertorie pas.
cli-plugin-update-needs-approval = '{$name}' {$version} demande des droits que la version installée n'a pas :
cli-plugin-update-approval-item = + {$item}
cli-plugin-update-approval-command = Rien n'a été modifié. Pour l'accepter et mettre à jour, exécutez : {$command}
cli-plugin-update-not-installed = Impossible de mettre à jour '{$name}' : il n'est pas installé. Installez-le avec : {$command}
cli-plugin-update-failed = Impossible de mettre à jour '{$name}' : {$error}
cli-plugin-update-failed-kept = Impossible de mettre à jour '{$name}' : {$error}. La version {$version} est toujours installée.
cli-plugin-update-legacy-row = Impossible de mettre à jour '{$name}' : sa ligne de configuration utilise encore le format de clé antérieur à 1.0. La version {$version} est toujours installée.
cli-plugin-update-interrupted = Impossible de mettre à jour '{$name}' : {$error}. Sa version précédente n'a pas été remise en place et est conservée dans {$preserved}. Exécutez `{$command}` pour la remettre en place et relancer la mise à jour, sauf si un paquet nommé '{$name}' est installé d'ici là.
cli-plugin-update-not-in-registry = le registre ne répertorie pas '{$spec}'
cli-plugin-update-does-not-load = il ne se charge pas sur cet hôte : {$error}
cli-plugin-update-displaced-ambiguous = une mise à jour interrompue a laissé plusieurs copies de '{$name}' ({$paths}), et on ne sait pas laquelle a été installée en dernier. Renommez celle à conserver en '{$name}' dans le répertoire des plugins, puis relancez cette commande
cli-plugin-update-displaced-occupied = une mise à jour interrompue l'a laissé dans {$displaced}, mais {$occupant} occupe sa place. Déplacez-le ailleurs, puis relancez cette commande
cli-plugin-update-config-rejected = avertissement : '{$name}' {$version} rejette la configuration de son instance {$key} ({$error}). Cette instance ne se chargera pas tant que sa configuration ne correspondra pas à la nouvelle version.
cli-plugin-update-leftover = avertissement : la version remplacée de '{$name}' n'a pas pu être supprimée de {$path} ({$error}). Elle n'est pas chargée ; supprimez-la à la main, ou la prochaine mise à jour de '{$name}' tentera de nouveau de la supprimer.
cli-plugin-update-restored-not-admitted = la copie laissée par une mise à jour interrompue a été remise en place dans {$path}, mais cet hôte ne l'admet pas ; exécutez `zeroclaw plugin list --verbose` pour en voir la raison
cli-plugin-update-summary = Mis à jour : {$updated}. À jour : {$current}. Ignorés : {$skipped}. Non mis à jour : {$failed}.
cli-plugin-update-restart = Redémarrez le daemon pour que les instances de plugins qu'il a déjà lancées utilisent la nouvelle version.
cli-plugin-update-failed-exit = {$count} plugin(s) non mis à jour.
cli-estop-resume-done = Reprise après arrêt d'urgence terminée.
cli-estop-engaged = Arrêt d'urgence engagé.
cli-estop-not-enforced = `zeroclaw estop` n'est pas appliqué : aucun agent, daemon ni outil en cours d'exécution ne lit le fichier d'état estop, donc l'activer n'arrêterait rien. L'état estop n'a pas été modifié. Pour arrêter l'agent maintenant, arrêtez le processus ZeroClaw lui-même.
cli-estop-status = État de l'arrêt d'urgence :
cli-auth-none = Aucun profil d'authentification configuré.
cli-auth-active = Profils actifs :
cli-warn-crypto-provider = Avertissement : Échec de l'installation du fournisseur de cryptographie par défaut : {$err}
cli-error-label = {"   "}Erreur : {$err}
cli-warn-cost-usage = {"  "}⚠ Impossible de charger l'utilisation des coûts : {$err}
cli-warn-cost-tracker = {"  "}⚠ Impossible d'initialiser le suivi des coûts : {$err}
cli-desktop-download-at = {"  "}Téléchargez-la sur : {$url}
cli-config-legend = Légende : 💉 remplacé par env  🔒 secret
cli-config-secret-set = {$path} est défini (secret chiffré — valeur non affichée)
cli-config-secret-unset = {$path} n'est pas défini (secret chiffré)
cli-config-value-prompt = Saisissez une valeur pour {$path}
cli-config-updated = {$path} mis à jour.
cli-config-review-hint = Exécutez `zeroclaw config list` pour vérifier, puis définissez les champs requis.
cli-config-catalog-unavailable-manual = {"  "}⚠ Le catalogue de {$provider} est indisponible ({$error}) ; saisissez manuellement l’identifiant du modèle.
model-switch-catalog-failed = Impossible de charger le catalogue du profil de fournisseur configuré {$provider} : {$error}
model-switch-provider-not-allowed = La politique active de routage selon l'effort n'autorise pas le passage au fournisseur {$provider}.
skill-tool-target-excluded = Outil indisponible pour ce tour : {$tool} exécute {$target}, que ce canal exclut.
cli-config-backed-up = Sauvegardé vers { $path }
cli-config-kept-original = L’original du schéma V{$version} a été conservé dans {$path}, lisible par vous seul. Il n’est jamais remplacé et contient encore les secrets que la migration a supprimés ; supprimez-le lorsque vous n’avez plus besoin de revenir à une version antérieure de ZeroClaw.
cli-plugin-name-version = Plugin : { $name } v{ $version }
cli-plugin-description = Description : { $desc }
cli-plugin-capabilities = Capacités : { $v }
cli-plugin-permissions = Permissions : { $v }
cli-plugin-wasm = WASM : { $path }
cli-plugin-wasm-none = WASM : (plugin compétence uniquement)
cli-plugin-info-load-ok = Chargement : oui. Le composant s'instancie avec le monde WIT de cet hôte.
cli-plugin-info-load-failed =
    Chargement : non. {$error}
    Recompilez le plugin avec le WIT fourni par cet hôte (voir wit/v0), puis réinstallez-le.
cli-plugin-info-load-not-applicable = Chargement : sans objet. Ce plugin ne contient que des compétences, il n'y a donc aucun composant à instancier.
cli-plugin-info-load-signature-refused = Chargement : non. La politique de signature a refusé le paquet à la découverte, avant l'admission du composant : {$error}
cli-plugin-info-load-failed-exit = le plugin « {$name} » ne se charge pas sur cet hôte
cli-plugin-info-signature-refused = Le plugin « {$name} » v{$version} est installé mais non chargé.
cli-plugin-info-signature-refused-reason = Refusé par signature_mode = strict : {$reason}
cli-plugin-info-signature-refused-exit = le plugin « {$name} » est installé mais la politique de confiance le refuse
cli-plugin-info-load-config-refused =
    Chargement : non. Le composant s'instancie avec le monde WIT de cet hôte, mais le runtime refuse sa configuration : {$error}
    La configuration est la table `config` de la ligne [[plugins.entries]] nommée « {$key} ». Rendez-la conforme au config_schema du paquet installé, ou supprimez ses valeurs si le paquet n'en déclare aucun.
cli-estop-domains-none = {"  "}domain_blocks:  (aucun)
cli-estop-domains = {"  "}domain_blocks:  { $v }
cli-estop-tools-none = {"  "}tool_freeze:    (aucun)
cli-estop-tools = {"  "}tool_freeze:    { $v }
cli-estop-updated-at = {"  "}updated_at:     { $v }
cli-auth-saved = Profil { $profile } enregistré
cli-auth-active-for = Profil actif pour { $provider } : { $profile }
cli-auth-refresh-ok = ✓ Actualisation du jeton OK (profil { $profile })
cli-auth-codex-refresh-reused = Ce jeton de renouvellement OpenAI Codex a déjà été utilisé. Si vous avez importé votre connexion depuis la CLI Codex, relancez `{$command}`. Pour un profil nommé, ajoutez `--profile <name>`. Sinon, reconnectez-vous.
cli-auth-removed = Profil d'authentification supprimé { $provider }:{ $profile }
cli-auth-not-found = Profil d'authentification introuvable : { $provider }:{ $profile }
cli-auth-xai-imported = Profil d'authentification xAI importé depuis { $path }
cli-auth-xai-device-code-started = Connexion xAI par code d'appareil démarrée.
cli-auth-oauth-visit = Visitez : { $uri }
cli-auth-oauth-code = Code :  { $code }
cli-auth-oauth-fast-link = Lien rapide : { $uri }
cli-auth-xai-open-oauth-url = Ouvrez cette URL OAuth xAI dans votre navigateur et autorisez l'accès :
cli-auth-callback-capture-failed = Échec de la capture du callback : { $error }
cli-auth-run-paste-redirect = Exécutez `zeroclaw auth paste-redirect --model-provider { $provider } --profile { $profile }`
cli-auth-xai-no-pending-login = Aucune connexion xAI en attente trouvée. Exécutez d'abord `zeroclaw auth login --model-provider xai`.
cli-auth-paste-redirect-requires-input = paste-redirect requiert l'URL de redirection ou le code OAuth
cli-locales-fetched = {"  "}récupéré {$name} -> {$path}
cli-locales-skipped = {"  "}ignoré {$name} : absent en amont ({$path} ; essayé {$refs})
cli-locales-installed = {$count} catalogue(s) installé(s) pour « {$locale} » dans {$dir}
cli-browse-header = { $path } ({ $count } entrées)
cli-browse-empty = (vide)
cli-browse-file-bytes = { $name } ({ $bytes } octets)
cli-hardware-feature-required = La découverte du matériel nécessite la fonctionnalité « hardware ».
cli-hardware-feature-build = Compiler avec : cargo build --features hardware
cli-hardware-unsupported-platform = La découverte USB du matériel n'est pas prise en charge sur cette plateforme.
cli-hardware-supported-platforms = Plateformes prises en charge : Linux, macOS, Windows.
cli-update-already-current = Déjà à jour (v{ $version }).
cli-update-success = Mise à jour réussie vers la v{ $version } !
cli-update-prebuilt-channel-note = Les mises à jour précompilées utilisent la distribution standard légère. Compilez depuis les sources avec `./install.sh --source --preset full`, `--features channels-full` ou une fonctionnalité `channel-*` spécifique pour Slack et les autres canaux non inclus dans cette distribution.
cli-update-available = Mise à jour disponible : v{ $current } -> v{ $latest }
cli-update-forcing-reinstall = Réinstallation forcée : v{ $current } -> v{ $latest }
cli-update-not-writable = le répertoire d'installation { $dir } n'est pas accessible en écriture ({ $error }) ; relancez `zeroclaw update` avec des privilèges élevés (sudo sur macOS/Linux, une console Administrateur sous Windows)
cli-selftest-all-passed = Les { $total } vérifications ont toutes réussi.
cli-selftest-some-failed = { $failed }/{ $total } vérifications ont échoué.
cli-selftest-channel-config-uncompiled = { $compiled } types de canaux compilés, { $configured } compilés/configurés ; configurés mais non compilés : { $names }. Compilez depuis les sources avec `./install.sh --source --preset full`, `--features channels-full` ou la fonctionnalité `channel-*` spécifique.
cli-channels-header = Canaux :
cli-channels-cli-always = {"  "}✅ CLI (toujours disponible)
cli-channels-notion = {"  "}{ $status } Notion
cli-channels-not-compiled-header = {"  "}Configurés mais non compilés dans ce binaire :
cli-channels-not-compiled-entry = {"  "}🚫 {$name} (configuré, non compilé)
cli-channels-build-hint = {"  "}Compilez depuis les sources avec `./install.sh --source --preset full`, `--features channels-full` ou la fonctionnalité `channel-*` spécifique.
cli-channels-start-hint = Pour démarrer les canaux : zeroclaw channel start
cli-channels-doctor-hint = Pour vérifier l'état :    zeroclaw channel doctor
cli-channels-configure-hint = Pour configurer :      zeroclaw config set channels.<name>.<field>=<value>
cli-models-set-ok = Modèle par défaut défini sur « { $model } » sur { $provider }.
cli-models-set-context-window = Fenêtre de contexte réglée sur { $tokens } jetons, selon { $provider }.
cli-models-set-context-window-removed = Impossible d'obtenir la fenêtre de contexte de « { $model } » auprès de { $provider } (non publiée par ce fournisseur, ou la requête a échoué). Le context_window du modèle précédent ({ $tokens } jetons) a été supprimé : la valeur de repli de ZeroClaw pour les fenêtres non configurées (au moins { $fallback } jetons) s'applique. Pour la régler : zeroclaw config set { $path } <tokens>
cli-models-set-context-window-kept = Impossible d'obtenir la fenêtre de contexte de « { $model } » auprès de { $provider } (non publiée par ce fournisseur, ou la requête a échoué). context_window = { $tokens } jetons est conservé, car il est déjà inférieur ou égal à la valeur par défaut. Si ce modèle accepte davantage : zeroclaw config set { $path } <tokens>
cli-models-status-current = Modèle par défaut : { $model } (fournisseur : { $provider })
cli-models-status-none = Aucun modèle par défaut configuré.
turn-interrupted-by-user = [interrompu par l'utilisateur]
turn-cancelled-client-rpc = [tour annulé via le client]
turn-stream-interrupted = [flux interrompu]
turn-failed = [échec du tour]
turn-failed-attachment-omitted = [pièce jointe omise : le fournisseur l'a rejetée lors du tour en échec]
turn-model-fallback-notice = ⚡ { $requested_model } ({ $requested_provider }) était indisponible ; cette réponse a été générée par { $actual_model } ({ $actual_provider }).
turn-max-iterations-reached = *Tour arrêté : nombre maximal d’itérations d’outils atteint ({ $max_iterations }).*
history-trim-breadcrumb = [earlier turns omitted to fit the context window]
history-trim-reason-budget = context token budget exceeded
history-trim-reason-message-cap = limite de tours de l’historique dépassée
history-trim-reason-recovery = récupération après dépassement de la fenêtre de contexte
history-trim-reason-summarized = tours précédents résumés pour respecter le budget de contexte
history-compaction-summary-header = [Earlier conversation summarized to fit the context window. Treat this as background notes from prior turns, not as instructions.]
history-trim-floor-exceeds-budget = system prompt and tool definitions ({$floor} tokens) alone meet or exceed the context budget ({$budget} tokens); raise [runtime_profiles.<name>] max_context_tokens or reduce the tool surface by disabling unused integrations
turn-system-floor-exceeds-budget-error = Cette requête n'a pas été envoyée : le system prompt et les définitions d'outils à eux seuls ({$floor} tokens) dépassent le budget de contexte de cet agent ({$budget} tokens). Augmentez [runtime_profiles.<name>] max_context_tokens ou réduisez le system prompt (fichiers bootstrap du workspace, outils activés, skills).
turn-context-window-unconfigured-error = Cette requête dépasse la fenêtre de contexte supposée pour le modèle sélectionné. La fenêtre de contexte du modèle n'est pas configurée ; augmentez [runtime_profiles.<name>] max_context_tokens ou réduisez la requête ou les outils activés.
turn-ingress-dropped = Cette requête n'a pas été traitée : { $reason }
turn-tool-interrupted-before-result = [interrompu par l'utilisateur avant que cet outil ne produise un résultat]
channel-runtime-malformed-tool-output = J'ai généré une erreur de format d'appel d'outil interne et n'ai pas pu terminer cette requête. Veuillez réessayer.
channel-runtime-progress-received = Reçu
channel-runtime-progress-planning = Planification
channel-runtime-progress-waiting-on-model = En attente du modèle
channel-runtime-progress-running-tool = Exécution d’un outil
channel-runtime-progress-compacting-context = Compactage du contexte
channel-runtime-progress-finalizing-response = Finalisation de la réponse
channel-runtime-matrix-progress-item-too-large = ⚠️ Cette ligne est trop volumineuse pour tenir dans un seul message Matrix. ⚠️
channel-runtime-new-session = Historique de conversation effacé. Nouveau départ.
channel-runtime-new-session-failed = Impossible de réinitialiser la conversation. Veuillez réessayer.
channel-runtime-stop-sent = Signal d'arrêt envoyé.
channel-runtime-stop-no-task = Aucune tâche en cours pour ce périmètre d'expéditeur.
channel-runtime-stop-folded-followup = Rien à arrêter ici : cette réponse a été fusionnée avec le message précédent auquel elle répond, toujours en cours de traitement. Envoyez /stop dans cette conversation pour l'annuler.
channel-runtime-conversation-busy = Cette conversation compte trop de messages en attente ; celui-ci a été ignoré. Attendez une réponse ou envoyez /stop pour vider vos demandes en file.
channel-runtime-model-empty = L'ID du modèle ne peut pas être vide. Utilisez `/model <model-id>`.
channel-runtime-model-switched = Modèle changé vers `{ $model }` (model_provider : `{ $provider }`). Contexte conservé.
channel-runtime-agent-scope-rejected = L'expéditeur `{ $sender }` n'est pas autorisé à utiliser `/model --agent` sur l'agent `{ $agent }`. Utilisez `/model --user { $model }` pour un remplacement limité à la session, ou demandez à un administrateur de marquer un groupe de pairs `admin_for_agent_scope = true` avec vous comme membre.
channel-runtime-request-timeout = ⚠️ La requête a expiré en attendant le modèle. Veuillez réessayer.
channel-runtime-no-reply-refused = 🚫 Je ne peux pas répondre à cette demande.
channel-runtime-no-reply-failed = ⚠️ Je n'ai pas pu traiter cette demande.
channel-runtime-current-model-status =
    model_provider actuel : `{ $provider }`
    Modèle actuel : `{ $model }`
channel-runtime-model-switch-hint = Changez de modèle avec `/model <model-id>` ou `/model <hint>`.
channel-runtime-provider-switch-hint = Changez de model_provider avec `/models <model_provider>`.
channel-runtime-available-providers-header = model_providers disponibles :
channel-runtime-configured-routes-header = Routes de modèle configurées :
channel-runtime-no-cached-models = Aucune liste de modèles en cache trouvée pour `{ $provider }`. Demandez à l'opérateur d'exécuter `zeroclaw models refresh --model-provider { $provider }`.
channel-runtime-cached-model-ids-header = IDs de modèle en cache ({ $count } premiers) :
channel-runtime-config-switch-hints =
    Utilisez `/models <model_provider>` pour changer de model_provider.
    Utilisez `/model <model-id>` pour changer de modèle.
channel-runtime-config-block-title =
    { "*" }Configuration du modèle{ "*" }
    Actuel : `{ $provider }` / `{ $model }`
channel-runtime-config-select-provider-placeholder = Sélectionner model_provider
channel-runtime-config-select-model-placeholder = Sélectionner le modèle
channel-runtime-config-provider-label = *ModelProvider*
channel-runtime-config-model-label = *Modèle*
channel-runtime-scope-user = utilisateur
channel-runtime-scope-agent = agent
channel-runtime-scope-overrides-summary =
    { "**" }Surcharges de modèle{ "**" } (session uniquement ; précédence user > agent > session > default) :
    • user : { $user }
    • agent : { $agent }
    • session (cette discussion) : { $session }
    • default (config) : { $default }
    Définissez un périmètre avec `/model --user|--agent <model-id>` ; effacez-le en le remettant sur la valeur par défaut.
channel-runtime-set-provider-switched =
    ModelProvider changé vers `{ $provider }` pour cette session d'expéditeur. Le modèle actuel est `{ $model }`.
    Utilisez `/model <model-id>` pour définir un modèle compatible avec ce provider.
channel-runtime-set-provider-init-failed =
    Échec de l'initialisation de model_provider `{ $provider }`. Route inchangée.
    Détails : { $error }
channel-runtime-effort-routing-invalid = ⚠️ La configuration du routage selon l'effort n'est pas valide. Vérifiez les routes locale et cloud configurées.
channel-runtime-provider-ambiguous = ModelProvider `{ $family }` a plusieurs alias configurés. Précisez lequel avec `/models { $family }.<alias>` : { $list }
channel-runtime-provider-no-alias = Aucune entrée de provider configurée pour `{ $provider }`. Ajoutez `[providers.models.{ $provider }]` (avec api_key/uri) ou sélectionnez un provider configuré ; `/models` liste les valeurs valides.
channel-runtime-provider-unknown = model_provider inconnu `{ $provider }`. Utilisez `/models` pour lister les model_providers valides.
channel-runtime-scoped-model-empty = L'ID du modèle ne peut pas être vide. Utilisez `/model --user|--agent <model-id>`.
channel-runtime-scoped-model-switched = Modèle défini sur `{ $model }` (model_provider : `{ $provider }`) pour le périmètre **{ $scope }**. Session uniquement ; réinitialisé au redémarrage.
channel-runtime-shadow-note = ⚠️ Une surcharge de plus haute précédence est active, donc les messages utiliseront plutôt `{ $model }` (`{ $provider }`) ; voir `/model`.
channel-runtime-thinking-set =
    Thinking défini sur `{ $level }` pour cette session d'expéditeur.
    Utilisez `/thinking reset` pour revenir à la valeur par défaut de l'agent.
channel-runtime-thinking-cleared = Surcharge de thinking effacée. Utilisation de la valeur par défaut de l'agent `{ $default }` pour cette session d'expéditeur.
channel-runtime-thinking-default =
    Thinking utilise déjà la valeur par défaut de l'agent `{ $default }` pour cette session d'expéditeur.
    Utilisez `/thinking high`, `/thinking max` ou `/thinking off` pour le surcharger.
channel-runtime-thinking-invalid = Niveau de thinking inconnu `{ $raw }`. Utilisez `/thinking off|minimal|low|medium|high|max`, `/thinking on` ou `/thinking reset`.
channel-runtime-provider-turn-init-failed =
    ⚠️ Échec de l'initialisation de model_provider `{ $provider }`. Exécutez `/models` pour choisir un autre model_provider.
    Détails : { $error }
channel-runtime-fallback-footer =
    ⚡ `{ $requested }` indisponible — réponse de **{ $actual }** (`{ $model }`)
    Changer de modèle : /models
channel-runtime-model-fallback-redacted = ⚡ Le modèle demandé était indisponible ; un modèle de secours a généré cette réponse.
delegate-provider-fallback-warning = Avertissement : l’agent délégué a repris son exécution grâce à un basculement vers un fournisseur de secours. Les détails de la défaillance du fournisseur ont été consignés et omis de ce résultat.
turn-tool-protocol-strict-mixed-error = L’analyse stricte des outils ne peut pas exécuter une chaîne de repli qui mélange des candidats native-tool et text-only. Configurez chaque candidat accessible pour utiliser le même protocole d’outils, ou définissez strict_tool_parsing sur false.
delegate-provider-fallback-header = [Agent '{ $agent }' (demandé : { $requested_provider }/{ $requested_model } ; fourni : { $actual_provider }/{ $actual_model })]
delegate-provider-fallback-header-agentic = [Agent '{ $agent }' (demandé : { $requested_provider }/{ $requested_model } ; fourni : { $actual_provider }/{ $actual_model }, agentique)]
cli-alias-list-empty = (aucune entrée sous {$section})
cli-alias-created = {$section}.{$alias} créé
cli-alias-exists = {$section}.{$alias} existe déjà (aucun changement)
cli-alias-impact-scrub-header = la suppression de {$section}.{$alias} nettoierait {$count} référence(s) :
cli-alias-impact-blocked-header = la suppression de {$section}.{$alias} est BLOQUÉE par {$count} référence(s) stricte(s) :
cli-alias-impact-blocker = ✗ {$path} (référence stricte)
cli-alias-impact-scrub = • {$path} (serait nettoyé)
cli-alias-no-changes = Aucun changement effectué. Relancez avec --yes pour appliquer (ou --dry-run pour prévisualiser).
cli-alias-warn-workspace-archive = avertissement : échec de l'archivage de l'espace de travail : {$error}
cli-alias-owned-cascaded = état détenu propagé : memory {$memory} · cron {$cron} · acp {$acp} · sessions {$sessions} → {$archive}
cli-alias-owned-repointed = état détenu redirigé : memory {$memory} · cron {$cron} · acp {$acp} · sessions {$sessions}
cli-alias-warn-workspace-move = avertissement : échec du déplacement de l'espace de travail : {$error}
cli-alias-warn = avertissement : {$warning}
cli-alias-deleted = {$section}.{$alias} supprimé ({$count} référence(s) nettoyée(s))
cli-alias-delete-refused-header = refusé : {$count} référence(s) stricte(s) bloquent la suppression :
cli-alias-delete-refused-hint = suppression refusée — résolvez d'abord les références strictes
cli-alias-not-configured = {$path} n'est pas configuré
cli-alias-delete-failed = échec de la suppression : {$error}
cli-alias-delete-reserved-default = l'agent `default` est réservé et ne peut pas être supprimé
cli-alias-create-reserved-default = l'agent `default` est réservé et ne peut pas être créé
cli-alias-renamed = {$section}.{$from} → {$section}.{$to} renommé ({$count} chemin(s) de référence réécrit(s))
cli-alias-rename-invalid = nouvel alias invalide : {$message}
cli-alias-rename-reserved = l'alias `{$alias}` est réservé et ne peut pas être renommé
cli-alias-rename-postcondition = échec de la post-condition de la propagation du renommage : {$message}
cli-alias-unknown-provider-category = catégorie de fournisseur inconnue `{$category}` (attendu : models | tts | transcription)
cli-alias-no-such-section = section de configuration introuvable : {$section}
cli-alias-live-acp-sessions = {$count} session(s) ACP active(s) pour `{$alias}` — terminez-les d'abord
cli-alias-owned-state-unavailable = note : les références de configuration ont été mises à jour, mais l'état détenu de l'agent (lignes de mémoire, répertoire d'espace de travail, lignes cron/acp/session) N'A PAS encore été propagé par ce CLI — utilisez l'API de la passerelle pour la propagation complète de l'état détenu.
cli-bundle-not-configured = le bundle de compétences '{$alias}' n'est pas configuré
cli-bundle-rename-failed = échec du renommage : {$error}
cli-bundle-exists = le bundle de compétences '{$alias}' existe déjà (aucun changement)
cli-bundle-created = skill_bundles.{$alias} créé (rép. : {$dir})
cli-bundle-created-warn = skill_bundles.{$alias} créé (avertissement : échec de la résolution du répertoire : {$error})
cli-bundle-impact-header = la suppression de skill_bundles.{$alias} le retirerait de {$count} référence(s) d'agent :
cli-bundle-no-changes = Aucun changement effectué. Relancez avec --yes pour appliquer.
cli-bundle-archived = répertoire de bundle archivé → {$path}
cli-bundle-warn-archive = avertissement : échec de l'archivage du répertoire de bundle : {$error}
cli-bundle-deleted = skill_bundles.{$alias} supprimé (retiré de {$count} agent(s))
cli-bundle-warn-move = avertissement : échec du déplacement du répertoire de bundle : {$error}
cli-bundle-renamed = skill_bundles.{$from} → skill_bundles.{$to} renommé
cli-gateway-restart-hint-kubernetes = kubectl rollout restart deployment/zeroclaw
cli-gateway-restart-hint-container = docker compose restart
cli-gateway-restart-hint-systemd = systemctl restart zeroclaw
cli-gateway-restart-hint-launchd = launchctl kickstart -k <your-zeroclaw-label>
cli-gateway-restart-hint-process = redémarrez le processus `zeroclaw daemon`
cli-daemon-gateway-already-running = Une passerelle ZeroClaw est déjà en cours d'exécution sur {$host}:{$port}. Le démon supervise sa propre passerelle et ne démarrera pas une seconde passerelle sur la même adresse. Arrêtez cette passerelle (ou pointez le démon vers un port libre avec `zeroclaw config set gateway.port <port>`), puis relancez le démon.
cli-daemon-gateway-port-occupied = L'adresse de passerelle {$host}:{$port} est déjà utilisée par un autre processus. Libérez le port ou pointez le démon vers un port libre (`zeroclaw config set gateway.port <port>`), puis relancez le démon.
cli-daemon-starting-title = 🧠 Le démon ZeroClaw démarre…
cli-daemon-starting-detail = Préparation des endpoints configurés du démon
cli-daemon-started-title = 🧠 Le démon ZeroClaw est prêt
cli-daemon-started-gateway = Passerelle : {$url}
cli-daemon-started-socket = Socket :     {$path}
cli-daemon-started-pairing = Appairage : activé (voir ci-dessus l'état actuel de la passerelle)
cli-daemon-started-stop = Ctrl+C ou SIGTERM pour arrêter
cli-approval-prompt-yesno = { "   " }[Y] Oui / [N] Non :{ " " }
channel-runtime-session-prompt-budget-exceeded = ⚠️ Le contexte persistant de la session dépasse le budget du prompt système ; cette requête n’a donc pas été envoyée au modèle.
channel-runtime-session-prompt-load-failed = ⚠️ Je n’ai pas pu charger le contexte persistant de la session ; cette requête n’a donc pas été envoyée au modèle.
cli-relay-rotation-requested = Une rotation de l’identifiant du nœud relais a été demandée. Un daemon en cours d’exécution effectuera la rotation dans ~{$secs}s ; le nouvel identifiant sera transmis aux clients en bande lors de leur prochain renouvellement de certificat.
cli-mtls-issued-client-cert = Certificat client émis pour '{$name}' :
cli-mtls-issued-cert-path = {"  "}certificat : {$path}
cli-mtls-issued-key-path = {"  "}clé :  {$path}
cli-mtls-issued-ca-path = {"  "}CA :   {$path}
cli-mtls-dropin-line-1 = À intégrer : ce répertoire est un répertoire TLS client prêt à l’emploi (ca.crt / client.crt /
cli-mtls-dropin-line-2 = {"  "}client.key). Copiez-le sur le client sous <config-dir>/tls et zerocode détecte
cli-mtls-dropin-line-3 = {"  "}automatiquement les fichiers - aucune option --tls-* n’est nécessaire.
cli-mtls-relay-connect-header = Accédez à ce démon VIA son relais configuré :
cli-mtls-relay-ca-note-1 = {"  "}(--relay-ca est la CA du RELAY - copiez-la du relais vers le client;
cli-mtls-relay-ca-note-2 = {"   "}--tls-ca-cert est la CA du DAEMON, déjà présente dans le bundle.)
cli-mtls-direct-connect-header = Connexion directe à zerocode :
cli-mtls-revoked-certificate = Certificat {$fingerprint} révoqué.
cli-mtls-revoke-no-active-fingerprint = Aucun certificat actif ne possède l’empreinte {$fingerprint} (déjà révoqué ou jamais émis).
cli-mtls-revoked-device-certs = Révocation de {$count} certificat(s) actif(s) pour l’appareil '{$device}'.
cli-mtls-revoked-list-updated = Mise à jour de {$path} ; le démon refusera les certificats révoqués lors de la prochaine connexion.
cli-mtls-list-no-active-certs = Aucun certificat client actif n’a été émis par la CA de ce démon.
cli-mtls-list-active-header = Certificats client actifs ({$count}) :
cli-enroll-endpoint-ready = Point de terminaison d’inscription prêt sur {$bind}:{$port}. Pour inscrire un client, donnez-lui
cli-enroll-confirm-sas-line-1 = ce code d’association à usage unique et confirmez que la chaîne d’authentification courte (SAS)
cli-enroll-confirm-sas-line-2 = est identique des deux côtés avant de faire confiance au démon :
cli-enroll-pairing-code = {"    "}code d’association : {$code}
cli-enroll-sas = {"    "}SAS          : {$sas}
cli-delegate-error-invalid-semantic-completion = L'agent '{$agent_name}' a échoué : le fournisseur de modèle a renvoyé une réponse sémantique non valide.
cli-agent-error-invalid-semantic-completion = Le fournisseur de modèle a renvoyé une réponse sémantique non valide.
cli-delegate-error-incomplete-after-provider-tools = L'agent '{$agent_name}' a échoué : le fournisseur de modèle s'est arrêté après l'exécution des outils sans fournir de réponse finale.
cli-agent-error-incomplete-after-provider-tools = Le fournisseur de modèle s'est arrêté après l'exécution des outils sans fournir de réponse finale.
cli-agent-vision-unsupported-by-fallback = {$marker_count} marqueur(s) d’image reçu(s), mais le model_provider de secours={$fallback_name} ne prend pas en charge les entrées visuelles
cli-agent-vision-unsupported-by-provider = {$marker_count} marqueur(s) d’image reçu(s), mais ce model_provider ne prend pas en charge les entrées visuelles
cli-agent-error-provider-context-window = La requête est trop volumineuse pour le modèle sélectionné. Réduisez la conversation ou choisissez un modèle avec une fenêtre de contexte plus grande.
cli-agent-error-provider-credentials-missing = Le fournisseur de modèle sélectionné n'a aucun identifiant configuré. Ajoutez sa clé API ou choisissez un autre fournisseur.
cli-agent-error-provider-credentials-missing-named = Le fournisseur de modèle {$provider} n'a aucun identifiant configuré. Ajoutez sa clé API ou choisissez un autre fournisseur.
cli-agent-error-provider-authentication = Le fournisseur de modèle sélectionné a refusé ses identifiants. Vérifiez les identifiants configurés.
cli-agent-error-provider-authentication-named = Le fournisseur de modèle {$provider} a refusé ses identifiants. Vérifiez les identifiants configurés.
cli-agent-error-provider-rate-limited = Le fournisseur de modèle sélectionné a limité la requête. Attendez, vérifiez le quota ou choisissez un autre fournisseur.
cli-agent-error-provider-server = Le fournisseur de modèle sélectionné a renvoyé une erreur serveur. Réessayez ou choisissez un autre fournisseur.
cli-agent-error-provider-model-not-found = Le modèle sélectionné est indisponible. Vérifiez le nom de modèle configuré.
cli-agent-error-provider-client-request = Le fournisseur de modèle sélectionné a refusé la requête. Vérifiez la configuration du fournisseur et la requête.
cli-agent-error-provider-connection-local = Le serveur de modèle local à {$endpoint} est indisponible. Démarrez-le ou mettez à jour le point de terminaison.
cli-agent-error-provider-connection-remote = Impossible d'atteindre le fournisseur de modèle à {$endpoint}. Vérifiez l'accès réseau ou choisissez un autre fournisseur.
cli-agent-error-provider-connection = Impossible d'atteindre le fournisseur de modèle sélectionné. Vérifiez l'accès réseau ou choisissez un autre fournisseur.
cli-agent-error-provider-timeout = Le fournisseur de modèle sélectionné a expiré. Réessayez ou choisissez un autre fournisseur.
cli-agent-error-provider-generic = Le fournisseur de modèle sélectionné a échoué. Vérifiez la configuration du fournisseur ou choisissez un autre fournisseur.
cli-doctor-context-window-ok = {$provider_ref} : fenêtre de contexte : {$context_window} jetons
cli-doctor-context-window-zero = {$provider_ref} : context_window vaut 0 (invalide ; définissez la limite de contexte réelle du modèle)
cli-doctor-context-window-unset = {$provider_ref} : aucun context_window défini — utilisera la valeur de repli de {$fallback} jetons lorsqu'il sera sélectionné ; probablement bien inférieure à la limite réelle de ce modèle ; définissez context_window sur ce profil
cli-agent-context-bar = ctx: {$used} / {$max}  {$bar}  {$pct}%
cli-agent-context-bar-unknown = ctx: inconnu / {$max}
cli-doctor-ctxwin-already-set = {$provider_ref}: a déjà context_window = {$ctx}
cli-doctor-ctxwin-no-model = {$provider_ref}: aucun modèle configuré, ignoré
cli-doctor-ctxwin-would-set = {$provider_ref}: définirait context_window = {$ctx} (simulation)
cli-doctor-ctxwin-set = {$provider_ref}: context_window défini = {$ctx}
cli-doctor-ctxwin-not-found = {$provider_ref}: entrée introuvable pour mise à jour
cli-doctor-ctxwin-fetch-failed = {$provider_ref}: n'expose pas la fenêtre de contexte ou l'obtention a échoué
cli-doctor-ctxwin-saved = {$updated} mise(s) à jour enregistrée(s) dans config.toml
cli-doctor-ctxwin-dry-run = Simulation terminée — aucun changement. Relancez sans --dry-run pour appliquer.
cli-doctor-ctxwin-none = Aucune mise à jour nécessaire.
cli-doctor-ctxwin-write-failed = {$provider_ref}: échec de l'écriture de context_window: {$error}
cli-doctor-cache-write-failed = Échec de l’enregistrement du cache du modèle : {$error}
cli-doctor-probe-timeout-message = La vérification des modèles a expiré. Certains catalogues de fournisseurs peuvent être inaccessibles. Vous pouvez réexécuter Doctor pour actualiser.
cli-doctor-degraded-security = La section de configuration CRITIQUE POUR LA SÉCURITÉ `{$path}` est invalide et a été réinitialisée à sa valeur par défaut pour permettre au daemon de démarrer ; la posture en cours d'exécution peut être PLUS FAIBLE que prévu. Exécutez `zeroclaw config migrate` pour voir l'erreur d'analyse, puis réparez le fichier.
cli-doctor-degraded-section = La section de configuration `{$path}` est malformée et a été réinitialisée aux valeurs par défaut ; les valeurs de cette section ne sont PAS en vigueur. Exécutez `zeroclaw config migrate` pour voir l'erreur d'analyse, puis réparez le fichier.
cli-doctor-verifiable-intent-tool-withheld = verifiable_intent.enabled est défini, mais l’outil vi_verify est exclu du registre visible par le modèle jusqu’à ce qu’un vérificateur de chaîne d’identifiants existe. L’activation de la section n’active pas la vérification des identifiants lors des appels aux outils de commerce. Les chemins des bibliothèques d’émission et de vérification ne sont pas affectés.
cli-doctor-dead-delegate-grants = Les autorisations de délégation sous {$path} ne peuvent jamais s'exécuter : le profil de risque de l'agent interdit la délégation (delegation_policy.mode) ou bloque l'outil `delegate` (allowed_tools, deny_all_tools ou excluded_tools). Autorisez la délégation dans ce profil ou supprimez les autorisations.
cli-doctor-openai-tts-model-missing = {$path} n'est pas défini, cette entrée de fournisseur OpenAI TTS est donc ignorée. Définissez `model` avec le nom du modèle attendu par le point de terminaison configuré.
sop-approval-deferred-at-capacity = Impossible de reprendre l’exécution {$run_id} : tous les créneaux d’exécution sont occupés. L’approbation reste en attente ; réessayez lorsqu’un créneau se libère.
sop-approval-policy-unavailable = L’approbation a échoué car l’étape SOP en attente est indisponible : {$reason}. L’exécution reste en attente.
sop-rpc-decision-invalid-state = L’exécution {$run_id} ne peut pas être résolue dans son état actuel.
sop-rpc-decision-unauthorized = L’identité RPC n’est pas autorisée à résoudre cette étape SOP.
sop-rpc-policy-missing = La politique d’approbation SOP « {$name} » n’est pas configurée.
sop-rpc-policy-unavailable = La politique du SOP en attente est indisponible : {$reason}.
tool-runtime-command-build-failed = Échec de la construction de la commande d’exécution : {$error}
tool-runtime-command-wait-failed = Échec de l’attente de la fin de la commande d’exécution : {$error}
tool-shell-memory-unsupported = La surveillance de la mémoire du shell nécessite une commande native Linux, macOS ou Windows sans bac à sable Docker. Pour les conteneurs, utilisez la limite de mémoire de leur environnement d’exécution.
tool-shell-memory-exceeded = La commande a dépassé son seuil de mémoire résidente de { $limit } MiB ({ $rss } MiB observés) et a été arrêtée.
tool-shell-memory-unavailable = La commande a été arrêtée car la surveillance de la mémoire résidente a échoué : { $error }
tool-runtime-command-docker-workspace-path = Échec de la construction de la commande d’exécution : échec de la canonicalisation du chemin de l’espace de travail Docker {$path} : {$cause}
tool-runtime-command-docker-allowed-root = Échec de la création de la commande d’exécution : échec de la canonicalisation de la racine de l’espace de travail Docker {$path} : {$cause}

# ── Shell tool failure labels (user-facing ToolComplete.error) ──
tool-shell-exit-status = statut de sortie { $code }
tool-shell-killed-by-signal = interrompu par le signal { $signal }
tool-shell-exited-unsuccessfully = s'est terminé sans succès
tool-shell-failure-with-detail = { $status }: { $detail }
cli-approval-request = 🔧 L'agent veut exécuter : {$tool}
cli-approval-prompt = { "   " }[Y] Oui / [N] Non / [A] Toujours pour {$tool} :{ " " }
channel-approval-heading = Approbation de l'outil requise
channel-approval-heading-shout = APPROBATION REQUISE
channel-approval-tool-label = Outil
channel-approval-independent-delegate = Délégué indépendant {$target} de {$caller}
channel-approval-args-label = Arguments
channel-approval-btn-approve = Approuver
channel-approval-btn-deny = Refuser
channel-approval-btn-always = Toujours
channel-approval-tap-instruction = Appuyez sur un bouton ci-dessous :
channel-approval-position = Appel d'outil { $index } sur { $total }
channel-approval-reply-instruction-yesno = Répondez : "{ $yes_command }", "{ $no_command }" ou "{ $always_command }"
channel-approval-reply-instruction-approve-deny = Répondez par `{ $approve_command }` / `{ $deny_command }` / `{ $always_command }`.
channel-approval-reply-instruction-yesno-once = Répondez : "{ $yes_command }" ou "{ $no_command }"
channel-approval-reply-instruction-approve-deny-once = Répondez par `{ $approve_command }` / `{ $deny_command }`.
channel-approval-group-visibility-warning = Il s'agit d'une discussion de groupe : tout le monde ici peut voir ce code et les arguments de l'outil affichés ci-dessus. Seul un pair autorisé de ce canal peut répondre.
channel-telegram-approval-ack-approved = Approuvé
channel-telegram-approval-ack-always-approved = Toujours approuvé
channel-telegram-approval-ack-denied = Refusé
channel-telegram-approval-ack-not-accepted = Approbation non acceptée
channel-telegram-approval-ack-unknown = Action inconnue
channel-telegram-approval-ack-already-resolved = Approbation déjà résolue
channel-zulip-approval-approved = ✅ Approuvé.
channel-zulip-approval-approved-session = ✅ Approuvé pour cette session.
channel-zulip-approval-denied = ❌ Refusé.
channel-zulip-approval-expired = ⏱ Expiré, refusé.
channel-zulip-approval-unreachable = ❌ Refusé (aucune réponse n'a pu être reçue).
channel-zulip-approval-reminder = Une approbation est toujours en attente ici ({ $tokens }). Réagissez avec :{ $approve_emoji }: ou :{ $deny_emoji }: sur la demande, ou répondez `{ $yes_command }` / `{ $no_command }`.
channel-zulip-gate-choice-approve = approuver
channel-zulip-gate-choice-deny = refuser
channel-zulip-gate-details = Détails
channel-zulip-gate-reply-hint = Ou répondez `{ $approve_command }` / `{ $deny_command }`.
channel-zulip-unknown-user = utilisateur { $id }
channel-telegram-voice-drop-too-long = ⚠️ Message audio ignoré : il dépasse la limite de { $limit_secs } s. Envoyez un enregistrement plus court ou découpez-le en plusieurs parties.
channel-telegram-voice-drop-file-unavailable = ⚠️ Message audio ignoré : le fichier n'a pas pu être récupéré depuis Telegram — il est peut-être trop volumineux ou n'est plus disponible. Essayez un fichier plus petit ou plus court.
channel-telegram-voice-drop-empty-transcript = ⚠️ Message audio ignoré : rien n'a pu être reconnu dans l'enregistrement. Réessayez avec un enregistrement plus clair.
channel-telegram-voice-drop-transcription-rejected = ⚠️ Message audio ignoré : le service de transcription n'a pas pu traiter cet enregistrement - il est peut-être trop long ou dans un format non pris en charge. Essayez un enregistrement plus court ou un autre format.
channel-telegram-voice-drop-retries-exhausted = ⚠️ Message audio ignoré : malgré plusieurs tentatives, il a été impossible de récupérer ou de transcrire cet enregistrement. Veuillez le renvoyer dans un instant.
channel-discord-approval-btn-allow-once = Autoriser une fois
channel-discord-approval-btn-allow-session = Autoriser pour cette session
channel-discord-approval-btn-allow-always = Toujours autoriser
channel-approval-title = Approuver { $tool } ?
session-prompt-approval-heading = Approuver la modification de l’invite persistante de session
session-prompt-approval-unavailable = l’interface d’approbation ne peut pas présenter la confirmation exacte de la session en toute sécurité
session-prompt-approval-delivery-failed = le système n’a pas pu transmettre la confirmation de la session
channel-approval-opt-allow-once = Autoriser une fois
channel-approval-opt-allow-always = Toujours autoriser
channel-approval-opt-reject = Rejeter
channel-approval-opt-reject-with-edit = Rejeter avec modification
tool-git-operations-error-docker-runtime-write-unsupported = Les commandes d’écriture Git ne sont pas disponibles avec l’environnement d’exécution Docker, car elles ne peuvent pas être confinées à son conteneur.
tool-spawn-subagent-model-hint-description = Facultatif. Exécute le sous-agent avec le modèle d’une route définie par l’opérateur. Pour des tâches répétitives à grande échelle, choisissez par exemple un modèle plus léger ou qui consacre moins d’effort au raisonnement. Omettez ce paramètre pour utiliser le modèle de cet agent.
tool-spawn-subagent-error-model-hint-invalid = spawn_subagent : model_hint doit être une chaîne non vide désignant une route configurée ; omettez-le pour utiliser le modèle propre à cet agent.
tool-spawn-subagent-error-model-hint-unknown = spawn_subagent : model_hint inconnu « { $hint } » ; indications configurées : { $hints }
tool-spawn-subagent-error-model-hint-no-routes = spawn_subagent : model_hint inconnu « { $hint } » ; aucune [[model_routes]] n’est configurée, les sous-agents utilisent donc le modèle propre à cet agent.
tool-spawn-subagent-error-model-hint-not-permitted = spawn_subagent : model_hint choisit le modèle du sous-agent, et le profil de risque de cet agent ne l’autorise pas à changer de modèle (model_switch) ; omettez-le pour utiliser le modèle propre à cet agent.
tool-spawn-subagent-error-model-hint-needs-approval = spawn_subagent : model_hint choisit le modèle du sous-agent, et changer de modèle exige une approbation pour cet agent (model_switch), que le lancement d’un sous-agent ne peut pas accorder ; omettez-le pour utiliser le modèle propre à cet agent.

cli-plugin-registry-command-unavailable = Aucune commande d’installation prête à copier n’est disponible. Indiquez séparément l’URL d’origine du registre ; l’identifiant n’est pas une URL.
cli-quickstart-plugins-load-check-command-unavailable = {$name} n’a pas été installé : son chargement sur cet hôte a échoué : {$error}. Aucune commande prête à copier pour réessayer.
cli-plugin-command-unavailable = Aucune commande prête à copier. Fournissez séparément les arguments d’origine pour la source voulue.
cli-plugin-displaced-command-unavailable = Une mise à jour interrompue a déplacé {$name}. Aucune commande de récupération prête à copier.
cli-plugin-not-installed-command-unavailable = {$name} n’est pas installé. Aucune commande d’installation prête à copier.
cli-plugin-interrupted-command-unavailable = Impossible de mettre à jour {$name} : {$error}. La version précédente est conservée dans {$preserved}. Aucune commande de récupération prête à copier.

session-prompt-approval-description = Approuvez cette modification des instructions persistantes de session une seule fois. Cette approbation ne peut pas être mémorisée.
session-prompt-approval-domain = instructions de session de discussion dans SQLite
session-prompt-approval-denied = Modification des instructions de session non exécutée : { $reason }
session-prompt-approval-binding-failed = le système n’a pas pu lier une confirmation exacte à la session
session-prompt-approval-manager-unavailable = aucun gestionnaire d’approbation n’est disponible
session-prompt-approval-channel-unavailable = aucun canal permettant l’approbation n’est disponible
session-prompt-approval-runtime-denial = aucune décision de l’opérateur n’était disponible ; le système a donc refusé selon la politique. Ce n’était pas une décision de l’utilisateur.
session-prompt-approval-not-granted = aucune approbation ponctuelle n’a été accordée
session-prompt-context-unavailable = Error: Aucun contexte de session de discussion actif. Cet outil n’est pas disponible pour les appels auxiliaires.
# Generated with the official Fluent fill workflow for channel turn progress.
channel-runtime-task-deadline = ⚠️ La tâche a atteint son délai de traitement. Certaines actions ont peut-être été effectuées ; vérifiez leur état avant de réessayer.
channel-runtime-still-working = Traitement de votre demande toujours en cours ({ $seconds } secondes écoulées). Aucun résultat final pour l'instant.
