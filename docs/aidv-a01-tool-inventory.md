# Inventaire outils, prompts et commandes — PC-A01

**Référence** : dépôt `picohermes`, branche `aidv-a01doc`, base `07a3efb` (28 décembre 2026). Inventaire en lecture seule ; aucune conclusion n'est tirée sans référence `fichier:ligne`.

**Constat transversal** : le preset de profil par défaut est `standard` (`crates/picochili/src/config.rs:74-109`), mais il **ne filtre aucun outil** aujourd'hui : `build_agent_tools_inner` ne lit jamais `config.profile.preset` (`crates/picochili/src/agent_tools.rs:1041-1195`), et `profile`/`ops` ne font que le reporter (`crates/picochili/src/profile.rs:23-45`, `crates/picochili/src/ops.rs:36-134`). Le filtrage réel vient des valeurs par défaut de `[tools.*]` et de `tools.disabled` (`config.rs:1280-1311`, `agent_tools.rs:1053-1099`).

## 1. Outilsets de sous-agent

`AgentToolset` est défini dans `crates/pico-agent/src/subagent.rs:54-64` ; `parse` accepte des alias (`:67-75`), `as_str` expose les noms canoniques (`:77-84`) et `is_read_only` ne considère que `Engineering` comme mutant (`:86-88`).

| Toolset | Outils exacts de `tool_names()` | Référence |
|---|---|---|
| `ReadOnly` (défaut) | `read_file`, `list_dir`, `session_search`, `status` | `subagent.rs:57,93` |
| `Research` | les 4 ci-dessus + `web_fetch`, `web_search` | `subagent.rs:59,94-101` |
| `Reviewer` | les 4 ci-dessus + `document_read` | `subagent.rs:61,102-108` |
| `Engineering` | les 4 ci-dessus + `write_file`, `patch_file`, `terminal`, `document_read` | `subagent.rs:63,109-118` |

- Les outils de délégation sont toujours refusés (`subagent.rs:122-128,545-549`) et l'ensemble effectif est l'intersection outil demandé / config parent / outils réellement exposés (`subagent.rs:554-610` ; `crates/picochili/src/subagent_tool.rs:300-321`).
- `ApprovalRoute` vaut `Denied` par défaut et `Owner` pour un outil mutant (`subagent.rs:134-140,172,194` ; `subagent_tool.rs:399-402,622`). Un sous-agent en lecture seule ne peut donc pas obtenir de route d'approbation.
- `builtin_profiles()` définit trois profils (`crates/picochili/src/agent_profiles.rs:279-321`) : `researcher` → `toolset = "research"` (`:281-290`), `developer` → `"engineering"` (`:294-305`), `reviewer` → `"reviewer"` (`:307-318`). Le profil est validé contre la politique de l'outil (`agent_profiles.rs:196-245`).
- **Seul outil généraliste présent dans les toolsets : `document_read`**, dans `Reviewer` et `Engineering` (`subagent.rs:107,117`). Absent de `ReadOnly` et `Research`.

## 2. Outils de l'agent principal

Le constructeur `crates/picochili/src/agent_tools.rs::build_agent_tools_inner` (`:1041-1195`) expose les specs retournés par `AgentTools::specs()` (`:759-819`). Les outils workspace viennent de `crates/pico-tools/src/workspace.rs:966-980`, avec une politique `allow_tools(ToolName::ALL)` (`crates/picochili/src/run.rs:688-705`). Dans le tableau ci-dessous, les chemins courts `registry.rs`, `devtools.rs`, `terminal.rs`, `ssh.rs`, `web.rs`, `memory.rs`, `skill.rs`, `documents.rs` sont sous `crates/pico-tools/src/` ; `agent_tools.rs`, `browser_tool.rs`, `semantic_cli.rs`, `subagent_tool.rs`, `agent_runs.rs` et `orchestra_tool.rs` sont sous `crates/picochili/src/`.

| Catégorie | Outils exacts (source de la spec) | Défaut `standard` |
|---|---|---|
| Fichiers / workspace | `read_file`, `list_dir`, `session_search`, `status`, `write_file`, `patch_file` (`crates/pico-tools/src/schema.rs:38-45` ; métadonnées `registry.rs:140-193`) | exposés ; écriture derrière `WriteGate` |
| Dev / code | `content_search` (`devtools.rs:387-401`), `git_status`, `git_diff` (`:402-426`), `run_preset` (`:427-441`), `terminal` (`terminal.rs:262-274`), `ssh_exec` (`ssh.rs:751-757`), `pipeline` (`agent_tools.rs:798-816`) | `content_search`, `terminal` actifs (`config.rs:1611-1621` pour terminal) ; `git`, `presets`, `ssh` désactivés (`config.rs:1337-1387,1632-1658`) ; `pipeline` vide par défaut (`config.rs:1308-1310`, `agent_tools.rs:1095-1096`) |
| Web / navigateur | `web_fetch`, `web_search` (`crates/pico-tools/src/web.rs:148-157`), `browser_navigate`, `browser_eval`, `browser_run` (`crates/picochili/src/browser_tool.rs:37-65`) | `web_fetch`/`web_search` activés (`config.rs:1552-1586`), `browser_*` désactivés (`:1469-1485`) |
| Mémoire / skills | `memory` (`memory.rs:197-203`), `memory_search` (`semantic_cli.rs:427-430`), `skill` (`skill.rs:143-150`) | `memory` et `skill` toujours ajoutés (`agent_tools.rs:761-763`) ; `memory_search` opt-in (`:1080-1082,1188-1193`) |
| Orchestration | `delegate` (`subagent_tool.rs:51-75`), `agents` (`agent_runs.rs:1515-1520`), `delegate_agents` (`orchestra_tool.rs:34-62`) | tous opt-in (`config.rs:1503-1545,1431-1455`) |
| Planification | `schedule_manage` (`agent_tools.rs:547-550,795-797`) | **exposé** dès que config et paths sont présents |
| Documents | `document_read` (`documents.rs:459-466`) | **désactivé par défaut** (`config.rs:1396-1408`) mais compilé et activable |
| Dynamic MCP | `mcp__<serveur>__<outil>` (`agent_tools.rs:475-479,776-778`) | seulement si `[[mcp.server]]` configuré |
| Diagnostic | `external_runner` (`registry.rs:356-365`) | métadonnée seulement, pas une spec de modèle (`agent_tools.rs:194-207`) |

Points explicites :

- **Bureautique** : `document_read` extrait le texte de PDF, DOCX et XLSX (`documents.rs:40-50,89-104` ; `office.rs:1-18`). Aucun outil de **création** DOCX/XLSX/PPTX : **absent du code à ce jour** ; `office.rs` ne fait que de l'extraction, sans OCR ni écriture (`office.rs:3-18`). `pptx` n'apparaît pas dans `DocFormat` (`documents.rs:40-50`).
- **Domotique / IoT** : aucun outil MQTT, Home Assistant, Zigbee ou équivalent : **absent du code à ce jour** (recherche `mqtt|iot|home.assistant` sans occurrence dans `pico-tools`, `pico-agent`, `picochili`, `pico-gateway`).
- **Veille généraliste dédiée** : aucun outil news, RSS ou météo : **absent du code à ce jour** (seules occurrences : fixtures/tests de transport et texte de test dans `run.rs:1317`). `web_fetch` et `web_search` sont des outils web génériques, pas des outils de veille dédiés ; ils restent utiles pour la documentation technique.
- **E-mail** : aucun outil e-mail appelable par le modèle : **absent du code à ce jour**. Il existe seulement un canal optionnel `[channels.email]` (`config.rs:952,1167-1199`) et un adaptateur `EmailChatApi` (`adapters.rs:1274-1286`), sans commande Telegram dédiée.
- **Cron / tasks / goals** : `schedule_manage` est le seul outil modèle de planification (`agent_tools.rs:548-550`). Il n'existe pas d'outil modèle `task_*` ni `goal_*` ; ces fonctions passent par les commandes Telegram (`command.rs:140-153,468-499`) et CLI (`cli.rs:162-188,230-348`).

### Déjà conforme et écarts

- **Déjà conforme** : aucun outil de création bureautique, aucun outil domotique/IoT, aucun outil news/RSS/météo, aucun outil e-mail modèle (constats ci-dessus) ; `document_read` est désactivé par défaut à l'exécution (`config.rs:1403-1409`) ; les toolsets sous-agent n'exposent ni e-mail, ni IoT, ni veille, ni création bureautique (`subagent.rs:91-120`) ; CLI et Telegram passent par le même pipeline de tour (`run.rs:930-933,990-992`).
- **Écart** : le commentaire de `Config` annonce « *Defaults keep both disabled* » pour `[tools.web]` et `[tools.terminal]` (`config.rs:39`), alors que `WebToolsConfig::default().enabled = true` (`:1573-1586`) et `TerminalToolsConfig::default().enabled = true` (`:1611-1621`) : le standard expose donc le web et le shell par défaut.
- **Écart** : `document_read` existe dans le binaire standard même s'il est désactivé par défaut ; le module `pico-tools::office` est toujours compilé (`crates/pico-tools/src/lib.rs:23-25`). C'est le principal point à traiter pour « retirer de la distribution standard ».

## 3. Prompts

- **Prompt principal par défaut** : `identity()` dans `crates/picochili/src/run.rs:101-109` : « *a concise single-user infrastructure assistant* », avec consigne « *Report incidents honestly, distinguish a failed API from an unreachable host* » (`run.rs:104-106`). C'est un cadrage infrastructure/exploitation, pas développement logiciel ; il mentionne aussi « Use tools to check evidence instead of guessing » (`:105`).
- **Assemblage** : `AssembledContext::to_messages` concatène identité, mémoire, user, skill active, catalogue de skills, résumé et historique dans un message système (`crates/pico-agent/src/context.rs:359-384`). Aucun autre prompt système par défaut n'est ajouté côté agent.
- **Délégation** : `DELEGATE_SYSTEM_PROMPT` (`subagent_tool.rs:44-46`) demande de travailler avec les seuls outils fournis, sans déléguer à nouveau.
- **Profils intégrés** (`agent_profiles.rs:281-320`) : `researcher` parle de « web and read-only tools » (`:283-285`), `developer` d'édition encadrée dans le workspace (`:296-298`), `reviewer` de « code and documents » (`:309-310`). La mention « documents » du reviewer est liée à `document_read` (`:309`, `subagent.rs:107`).
- **Prompt quotidien optionnel** : `daily_model_prompt` est un champ `Option<String>` (`config.rs:32-35`) ; le job quotidien reste désactivé si absent (`daemon.rs:2683-2691`). Aucune valeur par défaut de veille généraliste n'est fournie.

## 4. CLI et Telegram

### CLI (`picochili`)

`Command` top-level est défini dans `crates/picochili/src/cli.rs:23-227` (22 variantes) :

| Usage | Commandes top-level | Référence |
|---|---|---|
| Cœur agent / session | `Doctor`, `Setup`, `Run`, `Tui`, `Auth`, `Daemon`, `Status`, `Sessions`, `Update` | `cli.rs:24-93,199-215` |
| Travail logiciel / agent | `Skills`, `Tools`, `Memory`, `Profiles`, `Tasks`, `Cron`, `Workflow`, `Aidv` | `cli.rs:123-197` |
| Support / migration | `ImportHermes`, `ImportOpenclaw`, `Migrate` | `cli.rs:94-133` |
| **Non-dev explicite** | `Voice` (transcription/synthèse audio, `cli.rs:155-161,650-662`) ; `Probe` (sonde de supervision d'hôte Proxmox, `:216-226`) | handlers `:1270-1279,1509` |

`Aidv` est en lecture seule (`cli.rs:190-197,401-423`) ; aucune commande `mode` ou `feature` n'existe dans `Command` (`:23-227`).

### Telegram (`pico-gateway`)

Le registre statique `COMMANDS` contient 33 commandes (`crates/pico-gateway/src/telegram/command.rs:387-652`) : `status`, `new`, `reset`, `resume`, `cancel`, `verbose`, `streaming`, `agents`, `background`, `btw`, `task`, `goal`, `cron`, `tasks`, `memory`, `skills`, `tools`, `update`, `voice`, `send`, `help`, `start`, `version`, `model`, `think`, `usage`, `queue`, `steer`, `sessions`, `rename`, `retry`, `undo`, `compact`.

- **Non-dev** : `/voice` uniquement (`command.rs:188-191,533-539`), associé à la synthèse/réponse vocale ; `Send` est utile au dev (envoi d'un fichier du workspace, `:541-547`).
- **Dev / orchestration** : session, files d'attente, reprise, agents enfants, tâches, goals, cron, mémoire, skills, outils, modèle, usage, `/send`.
- `CommandFeatures` ne filtre aujourd'hui que `provider_controls`, `queue`, `history` et `compaction` (`command.rs:302-331`) ; aucune capacité `voice` ou `documents` n'est conditionnée. Le menu et l'aide suivent ces capabilities (`:662-704`).
- Aucune commande `/mode`, `/feature`, `/diff` ou `/verify` n'est enregistrée dans le registre (`:387-652`).

### Même règles pour les canaux

Le CLI (`cli.rs:892-914`) et le daemon Telegram (`daemon.rs:3127-3137`) convergent vers `execute_turn_core` (`crates/picochili/src/run.rs:930-933`), qui construit les mêmes outils (`run.rs:990-992`), la même identité (`run.rs:101-109,1024-1033`) et le même contexte. Un filtrage ajouté dans `build_agent_tools_inner` ou dans `identity()` s'applique donc aux deux canaux.

## 5. Plan d'application PC-A01

1. **Rendre le preset effectif dans le constructeur d'outils**
   - **Fichier/fonction** : `crates/picochili/src/agent_tools.rs::build_agent_tools_inner` (`:1041-1195`).
   - **Changement** : lire `config.profile.preset` et forcer `ensure_disabled(...)` pour tout outil hors périmètre en `Standard`/`Minimal`, `Workstation` restant le seul preset à autoriser les surfaces optionnelles.
   - **Risque/tests** : configurations existantes avec `[tools.documents] enabled = true` ; ajouter un refus explicite dans `ToolsConfig::validate` (`config.rs:2300-2303`) ou un avertissement de diagnostic. Le test `agent_tools.rs:1414-1459` qui active `document_read` doit être basculé en `Workstation` ; ajouter un cas `Standard` vérifiant l'absence de `document_read` dans `specs()`.
2. **Retirer `document_read`/office du build standard**
   - **Features** : `crates/pico-tools/Cargo.toml:13,19-21` → rendre `flate2` optionnel et ajouter `documents = ["dep:flate2"]` ; `crates/pico-tools/src/lib.rs:23-25` → `#[cfg(feature = "documents")]` sur `documents` et `office` ; `crates/picochili/Cargo.toml:31-40` → `documents = ["pico-tools/documents"]`, inclus seulement dans `workstation` (`:38`), pas dans `standard` (`:36`).
   - **Code** : adapter `crates/picochili/src/agent_tools.rs:17,58,526-529,1071-1073,1170-1178` et `crates/pico-tools/src/registry.rs:293-301` derrière la même feature.
   - **Risque/tests** : retirer `document_read` de `crates/picochili/src/tasks_cli.rs:277-288` ; adapter `crates/picochili/tests/daemon_e2e.rs:1352-1360`, `config.rs:4150-4190` et `cli.rs:1623-1626,1734-1735,2934-2947`.
   - **Documentation** : mettre à jour `README.md:148`, `docs/DISTRIBUTION.md:18-25` et `docs/STATUS.md:250-259`.
3. **Nettoyer les toolsets et profils**
   - **Changement** : `crates/pico-agent/src/subagent.rs:102-118` → retirer `document_read` de `Reviewer` et `Engineering` (ou le conditionner derrière la feature `documents` si `Workstation` doit le garder) ; `crates/picochili/src/agent_profiles.rs:309-310` → remplacer « code and documents » par « code » ; `agent_profiles.rs:281-298` → garder `researcher` pour la documentation technique et `developer` pour les éditions de code.
   - **Risque/tests** : tests de toolsets et profils (`subagent.rs:2083-2105`, `agent_profiles.rs:923-1044`) à ajuster.
4. **Recadrer les prompts**
   - **Prompt principal** : `crates/picochili/src/run.rs:101-109` → remplacer « infrastructure assistant » et la consigne incidents/API par un rôle d'agent de développement logiciel, avec refus explicite des demandes bureautiques, domestiques, de veille généraliste et IoT ; ajouter une phrase sur les deux modes (`Code`/`AIDV`) quand ils existeront.
   - **Prompts secondaires** : `crates/picochili/src/subagent_tool.rs:44-46` → ajouter « reste dans le périmètre logiciel demandé » ; `agent_profiles.rs:283-310` → aligner les trois prompts.
   - **Risque/tests** : faible ; aucun test ne fige le texte actuel (recherche « infrastructure assistant » limitée à `run.rs:104-106`). Ajouter une assertion sur le nouveau rôle.
5. **Retirer les surfaces non-dev du standard**
   - **CLI** : `crates/picochili/src/cli.rs:155-161,217-226,650-662` → supprimer ou gater derrière une feature `workstation` `Voice` et `Probe`, ainsi que leurs handlers `:1270-1279,1509`.
   - **Telegram** : `crates/pico-gateway/src/telegram/command.rs:188-191,533-539` → retirer `/voice` du registre standard ou l'ajouter à `CommandFeatures` (`:302-331`) avec `false` par défaut.
   - **Voix** : les notes vocales Telegram (`telegram_voice.rs`, `channels.telegram.voice_replies`, `config.rs:960-983`) et `voice_cli.rs` suivent le même gate.
   - **Risque/tests** : `cli.rs:2649-2665`, `command.rs:1288-1336`, tests e2e voix. Les commandes `Import*`/`Migrate` restent des utilitaires de migration, pas des outils généralistes.
6. **Conserver explicitement le reste**
   - `web_fetch`/`web_search`, `terminal`, `content_search`, `git_*`, mémoire/skills, `schedule_manage` et `ssh_exec` sont utiles au développement ou à l'orchestration des travaux logiciels ; aucune suppression n'est justifiée par l'inventaire.
   - Si l'acceptation exige zéro accès web en standard : basculer `WebToolsConfig::default().enabled` à `false` (`config.rs:1573-1586`) et conditionner `schedule_manage` (`agent_tools.rs:795-797`) en plus du prompt — décision à prendre, non imposée par le code actuel.
7. **Critère « deux modes disponibles »**
   - Aucune commande `mode` n'existe dans `cli.rs:23-227` ni dans `command.rs:387-652` ; `picochili aidv` ne fait qu'inspecter/vérifier (`cli.rs:190-197,401-423`). PC-A01 devra soit ajouter le point d'entrée de mode (probablement avec PC-A02/A03), soit constater que ce critère n'est pas encore satisfait.
   - **Tests d'acceptation à ajouter** : `specs()` standard sans `document_read`, aide CLI standard sans `voice`/`probe`, menu Telegram standard sans `/voice`, et vérification que le même gate s'applique au CLI et au daemon.