# PicoChili · État d'implémentation AIDV (vagues 1–3)

**Mise à jour : 28 décembre 2026 — branche `aidv-v1` (workspace 0.3.6).**

Ce document décrit ce qui est réellement implémenté et testé du pivot AIDV
(**Ask → Itemize → Do → Verify**) défini par la RFC
[`docs/picochili-aidv-v1.md`](picochili-aidv-v1.md). Il ne remplace pas la RFC :
en cas d'écart, la RFC est la cible et ce document l'état constaté dans le code.

> **Statut global** — Les vagues 1 à 3 sont livrées : moteur pur, persistance,
> git/worktrees, sandbox, façade d'orchestration et CLI de consultation. La
> vague 4 (rapport, démo, documentation, scénarios CLI) est en cours sur des
> branches séparées. Aucun flux interactif Ask, aucun sous-agent Coder/Verifier
> et aucun canal (Telegram/Hermes) ne sont branchés à ce jour.

## 1. Ce qui est livré

| Vague | Crate / module | Contenu | Tests |
|---|---|---|---|
| 1 | `crates/pico-aidv` | Moteur déterministe : `model.rs`, `state.rs` (transitions mission/ticket), `contract.rs`, `graph.rs`, `verify.rs`, `journal.rs` | 88 (`tests/contract.rs` 16, `tests/graph.rs` 21, `tests/journal.rs` 25, `tests/verify.rs` 15, `tests/e2e_mission.rs` 2, 9 unitaires dans `src/state.rs`) |
| 2 | `crates/pico-store` · `missions.rs` | Journal JSONL persistant par mission (`<root>/missions/<id>.jsonl`), append + `sync_all`, reprise torn-tail, réparation | 23 (`tests/missions.rs`) |
| 2 | `crates/pico-tools` · `git_ops.rs` | Opérations git d'écriture typées (argv direct, sans shell, timeout, sortie bornée) : branche, commit, worktree, diff | 17 (`tests/git_ops.rs`) |
| 2 | `crates/pico-tools` · `sandbox.rs` | Exécuteur isolé `bwrap` fail-closed + sonde (`probe_sandbox`) | 12 (`tests/sandbox.rs`) |
| 3 | `crates/pico-aidv-run` | Façade `MissionService` : `start_mission`, `run_ticket`, `verify_mission` | 10 (`tests/service.rs`) |
| 4 | `crates/pico-aidv-run` · `report.rs` | Rapport `MissionReport`, `render_text`, `MissionService::report` | 7 (`tests/report.rs`) |
| 4 | `crates/pico-aidv-run` · `examples/aidv_demo.rs` | Démo exécutable de bout en bout (dépôt git + sandbox + preuves + décision) | `cargo run -p pico-aidv-run --example aidv_demo` (exit 0) |
| 5 | `crates/pico-aidv` · Ask | Événements `AskQuestionAsked` / `AskAnswerRecorded` : replay validé (id unique, réponse liée, une seule réponse, phase Ask uniquement) ; `MissionRecord.questions` / `.answers` | 11 (`tests/ask.rs`) |
| 5 | `crates/pico-gateway` + `crates/picochili` | Commande Telegram `/aidv list|show ID|tickets ID|verify ID SHA` (lecture seule) : parsing gateway + dispatch dans les deux `on_command` + `BOT_COMMANDS` | 8 (`tests/aidv_telegram.rs`) + tests parsing gateway (167 au total) |
| 5 | `crates/picochili` · CLI | `picochili aidv report ID [--sha SHA]` (rapport texte via `pico_aidv_run::report`) | 5 ajoutés dans `tests/aidv_cli.rs` (16 au total) |
| 5 | `docs/aidv-a01-tool-inventory.md` | Inventaire factuel outils/prompts/commandes + plan PC-A01 (doc) | — |
| 6 | `crates/pico-aidv-run` · `draft.rs` | Protocole LLM déterministe : prompts Ask/contrat/tickets + parseurs JSON tolérants (fences) → `AskQuestion`/`Contract`/`Ticket` validés | 29 (`tests/draft.rs`) |
| 6 | `crates/pico-aidv-run` · `ask_flow.rs` (+ gates) | Cycle Ask (`open_ask`/`ask_question`/`record_answer`/`close_ask`) + gates (`record_contract`, `record_tickets`) | 8 (`ask_flow`) + 8 (`gates`) |
| 6 | `crates/pico-aidv-run` · `coder.rs` + `llmcoder.rs` | Boucle Coder (tentatives bornées, feedback, commit, preuves) + Coder LLM « protocole fichiers » | 6 + 13 |
| 6 | `crates/pico-aidv-run` · `auto.rs` + `parallel.rs` | Orchestration auto (`auto_ask`, `auto_itemize`, `auto_run_tickets`) + Do parallèle par vagues (threads, journal sérialisé, preuves mission-level sur SHA intégré) | 9 + 7 |
| 6 | `crates/pico-aidv-run` · `advisor.rs` + `examples/aidv_auto_demo.rs` | Avis de vérification LLM (prompt + parse, consultatif) + démo exécutable du pipeline auto complet sans réseau (exit 0, Verified) | 10 + exécution |
| 6 | `crates/picochili` · `aidv_flow.rs`, `aidv_mode.rs`, daemon + gateway `/feature`, `/mode` | Mode AIDV persistant par `(owner, chat, repo)` (`mode.json`), config `[aidv]`/`[aidv.models]` (ask/itemize/do/verify), Telegram `/mode [aidv|code]`, `/feature <demande>`, `/aidv answer|go|draft|confirm|reject|run` (brouillons hors journal, gates, `LlmCoder` + Do parallèle) | 401 (picochili) + 169 (gateway) |
| 6 | PC-A01 points 1 & 4 | Prompts recadrés développement logiciel ; preset `standard` n'expose plus `document_read` (Workstation seulement) | inclus picochili |
| 7 | `crates/picochili` · `aidv_chat.rs` | Conversation AIDV **naturelle** : texte libre, questions posées une par une, intentions (oui → confirm / autre → révision), `require_gates`, avis Verify consultatif, pointeur `current.json` par conversation | 8 (`tests/aidv_chat.rs`) |
| 7 | `crates/picochili` · `aidv_mode.rs` | Surcharges de modèle par phase **par conversation** (`models.json`, clé `owner|chat|repo|phase`) + précédence override → config → défaut | +6 (`tests/aidv_mode.rs`) |
| 7 | `crates/picochili` · `aidv_phase_model.rs` + `daemon.rs` + `aidv_telegram.rs` | `/aidv` (bascule AIDV ON), `/aidv off`, `/aidv model [phase spec|reset]` ; interception de `on_text` en mode AIDV → `handle_text` avec un runner par phase | 3 (`tests/aidv_wire.rs`) + tests handlers |
| 7 | `crates/picochili` · `aidv_chat_cli.rs` + `cli.rs` | `picochili aidv chat <texte>` (conversation naturelle hors Telegram, même store/pointeur) | 5 (`tests/aidv_chat_cli.rs`) |
| 7 | `docs/aidv-mode-design.md` | Design mis à jour : `/AIDV` + conversation naturelle + surcharges modèles | — |
| 4 | `crates/picochili` · `tests/aidv_e2e.rs` | E2E : mission créée par `MissionService` puis lue par la CLI sur le même store | 1 (`tests/aidv_e2e.rs`) |
| 3 | `crates/picochili` · `aidv_cli.rs` | CLI en lecture seule `picochili aidv list\|show\|tickets\|verify [--store DIR]` | 11 (`tests/aidv_cli.rs`) |

Les compteurs ci-dessus sont les fonctions `#[test]` présentes dans la branche.
Les suites existantes de `pico-tools`, `pico-store` et `picochili` ne sont pas
modifiées dans leur comportement par ces ajouts.

### 1.1 Moteur `pico-aidv`

Crate pure : aucun réseau, aucune horloge, aucun modèle. Invariants testés :

- `contract.rs` — contrat versionné (objectif, décisions, hypothèses, exclusions,
  critères `AC-xx`, contrôles obligatoires) et validation ; `new_contract`.
- `state.rs` — transitions légales mission (`Ask → Itemize → Do → Verify →
  Verified`, plus `Paused`/`Blocked`/`Cancelled` conservant la phase) et ticket
  (`Planned → Open → Ready → Running → Checking → Accepted`/`Ready`,
  `Blocked`) ; les transitions illégales et les sorties d'état terminal sont
  rejetées.
- `graph.rs` — `validate_graph`, `topological_order`, `ready_tickets` :
  cycles, dépendances inconnues et critères non couverts refusés.
- `verify.rs` — validation d'une preuve contre le contrat et le SHA courant
  (révision et SHA périmés, critère ou contrôle inconnu), `evaluate_mission`,
  et décision déterministe `decide` → `NextStep` (`Verified`, `ReturnToDo`,
  `ReturnToItemize`, `ReturnToAsk`, `Blocked`).
- `journal.rs` — journal en mémoire : append idempotent (`Appended` /
  `DuplicateIgnored`), séquence monotone, `replay` déterministe. Le journal est
  la source de vérité ; rejouer le même journal produit le même état.

### 1.2 Persistance `pico-store::missions`

`MissionStore` : un fichier JSONL par mission, identifiants validés
`[A-Za-z0-9_-]{1,64}` (pas de traversée de chemin), un seul écrivain par
mission (pas de verrou en v1). Un torn tail final (ligne sans `\n` ou JSON
tronqué) est ignoré au chargement et tronqué sur disque par `repair` ; toute
ligne complète invalide est une corruption ; un journal vide n'est pas
rejouable (`StoreError::Corruption`). `replay` délègue la validation d'ordre et
l'idempotence au moteur `pico-aidv::journal`.

### 1.3 Git et sandbox `pico-tools`

- `git_ops.rs` — `GitWorkspace`, `GitWriteConfig`, `GitOpError`. Argv direct vers
  `git`, environnement vidé, timeout dur, sortie bornée ; aucune opération
  destructive (`reset --hard`, `clean -fd`, force-push) exposée. Opérations :
  `is_repo`, `head_sha`, `current_branch`, `is_clean`, `create_branch`,
  `commit_all`, `add_worktree`, `remove_worktree`, `diff_stat` et validation des
  noms de branche (`validate_branch_name`).
- `sandbox.rs` — `probe_sandbox` et `run_isolated` via bubblewrap : chemin racine
  en lecture seule, worktree en lecture-écriture, `--unshare-net`,
  `--unshare-pid`, `--clearenv`, `--die-with-parent`, timeout et sortie bornée.
  **Fail-closed** : si la sonde échoue, `SandboxError::Unavailable` est retourné
  et aucune commande n'est exécutée.

### 1.4 Façade `pico-aidv-run::MissionService`

Orchestration déterministe (aucun modèle, aucun réseau) :

- `start_mission` — valide le contrat (révision 1) et tous les tickets
  (`Planned`), valide le graphe complet **avant toute écriture**, exige un
  journal vierge, puis journalise `MissionCreated` → `Itemize` →
  `ContractRecorded` → `TicketUpserted` (chaque ticket) → `Do`.
- `run_ticket` — exige la phase `Do` et un ticket `Planned`/`Open`/`Ready`
  (promu par `Planned → Open → Ready`), crée le worktree depuis `base` via
  `git_ops`, journalise `Running` avec le SHA candidat, puis exécute chaque
  `CheckRun` sous `run_isolated` et journalise une `Evidence` par contrôle
  (`Passed`, `Failed`, ou `NotRun` + ticket `Blocked` si l'isolation est
  indisponible, sans exécuter la suite). Transition finale : `Checking` →
  `Accepted` si tous les contrôles passent, sinon `Ready`.
- Journal Ask (vague 5) : `EventKind::AskQuestionAsked { question }` et
  `EventKind::AskAnswerRecorded { answer }`, acceptés uniquement en phase
  `Ask` (id de question unique, réponse à une question existante, une seule
  réponse par question, textes non vides). Rejoués dans
  `MissionRecord.questions` / `.answers`.
- `verify_mission` — passe `Do → Verify` si besoin, évalue les preuves contre
  `candidate_sha`, applique `decide` et transitionne : `Verified` → `Verified`,
  `ReturnToDo` → `Do`, `Blocked` → `Blocked` en phase Verify.
  `ReturnToItemize` et `ReturnToAsk` ne sont pas pris en charge par la façade
  et remontent une erreur de protocole.
- `report` — `MissionService::report(mission_id, candidate_sha)` construit un
  `MissionReport` (lecture seule) : état, phase, révision de contrat, résumé
  des tickets, `evaluation`/`decision` si contrat et SHA présents (SHA par
  défaut : `record.candidate_sha` puis dernière preuve), `delivery`
  (`LocalBranchVerified` si `Verified`, sinon `None`). `render_text` produit
  un rendu texte déterministe.

### 1.5 CLI `picochili aidv`

Commandes **strictement en lecture seule** (aucune n'écrit dans le journal ni
n'applique de transition ; `verify` constate une décision, il ne l'applique
pas). Store par défaut : `<data_dir>/aidv` ; `--store DIR` est une option
globale du sous-commande `aidv`.

```sh
picochili aidv list --store /path/to/aidv
picochili aidv show M17 --store /path/to/aidv
picochili aidv tickets M17 --store /path/to/aidv
picochili aidv verify M17 <candidate-sha> --store /path/to/aidv
picochili aidv report M17 [--sha <candidate-sha>] --store /path/to/aidv
```

Le même sous-ensemble est disponible sur Telegram : `/aidv list | show ID |
tickets ID | verify ID SHA` (lecture seule, même store `data_dir/aidv`).
`report` affiche `pico_aidv_run::report::render_text` (état, tickets,
évaluation/décision, livraison).

Codes de sortie (`crates/picochili/src/aidv_cli.rs`) :

| Code | Signification |
|---|---|
| `0` | succès ; pour `verify`, décision `Verified` |
| `2` | usage : identifiant de mission invalide |
| `3` | (`Policy`) pour `verify` : décision différente de `Verified`, ou mission sans contrat |
| `6` | (`StorageRecovery`) store/journal illisible ou mission introuvable |

Le store n'est jamais créé par ces commandes ; un store absent donne
« aucune mission » pour `list` et « mission introuvable » (code 6) pour une
mission demandée.

## 2. Architecture (dataflow)

```
            MissionService (pico-aidv-run)
              │  start_mission / run_ticket / verify_mission
              ▼
   ┌─────────────────────┐        git_ops (pico-tools)
   │   MissionStore      │◄──── worktree par ticket (branche depuis base)
   │ pico-store::missions│        │
   └─────────┬───────────┘        ▼
             │ JSONL append + sync_all    sandbox (bwrap, fail-closed)
             │                           │  execute CheckRun (argv, env)
             ▼                           ▼
   missions/<id>.jsonl ── replay ─► MissionRecord (pico-aidv::journal/model)
                                      │  Evidence → evaluate_mission
                                      ▼
                                 decide → NextStep → transitions
```

- **Écriture** : la façade est le seul écrivain ; chaque intention et chaque
  résultat sont journalisés (`Event` append-only, séquence strictement
  croissante, doublons ignorés).
- **Relecture** : `MissionRecord` est toujours reconstruit par `replay` du
  journal ; le CLI et le moteur partagent cette relecture.
- **Exécution** : un worktree git par ticket ; les contrôles sont exécutés par
  `sandbox::run_isolated` (bubblewrap), preuve liée à
  `(révision contrat, SHA candidat, check)` ; toute modification du candidat
  invalide les preuves finales.

## 3. Limites connues / non livré

- **Pas de flux Ask interactif** : le journal sait désormais enregistrer
  questions et réponses (`AskQuestionAsked` / `AskAnswerRecorded`), mais rien
  ne les émet encore (pas de contrat rédigé par un modèle, pas de saisie
  utilisateur interactive) ; `start_mission` enregistre un contrat déjà rédigé
  et passe directement à `Itemize`/`Do`.
- **Pas de sous-agents Coder/Verifier** branchés : `run_ticket` exécute des
  `CheckRun` fournis par l'appelant dans un worktree déjà créé, il n'écrit pas
  de code et ne délègue pas à un modèle. `verify_mission` applique la table de
  décision sur des preuves existantes, sans vérificateur LLM distinct.
- **Pas de budgets, de PR ni de GitHub Issues** : tickets locaux uniquement
  (journal), aucune publication distante, aucun lien `external_ref` exploité.
- **Pas de canal Telegram/Hermes** : seules la librairie et la CLI de lecture
  existent ; aucun adaptateur de conversation n'utilise AIDV.
- **Pas de benchmarks ni de mesure de coût**.
- **Reprise** : journal torn-tail et idempotence sont traités ; la
  réconciliation des actions externes (GitHub, processus) n'a pas d'objet
  puisque aucune action externe n'est émise. Pas de verrou inter-processus
  (un seul écrivain supposé).
- **Recette RFC §7** : les scénarios du moteur, de la façade, de la CLI et
  un parcours outillé réel (vrai dépôt git + sandbox + preuves + décision,
  voir `tests/aidv_e2e.rs` et l'exemple `aidv_demo`) sont couverts ; un
  parcours complet avec modèle et question utilisateur reste à faire.

## 4. Prochaines étapes (vague 8)

- Vague 7 livrée : `/aidv` bascule directe + **conversation naturelle** (le
  parcours Telegram est désormais `/aidv` → message libre → questions une par
  une → contrat → « oui » → plan → « oui » → exécution parallèle → avis Verify
  → rapport), surcharges de modèle par phase par conversation, `picochili
  aidv chat <texte>` en CLI.
- Reste à faire : **test grandeur nature avec un vrai LLM sur un dépôt GitHub**
  (aucun appel modèle réel tant que le daemon configuré ne l'a pas fait),
  arbitre multi-LLM (plusieurs avis), gate Do→Verify explicite,
  publication GitHub Issues avec réconciliation, budgets de tokens et PR
  optionnelle, benchmarks et mesure des faux succès, PC-A01 points 2/5
  (features Cargo, CLI/Telegram non-dev), Do par agent à outils complet
  (le `LlmCoder` protocole-fichiers est un v1).

## 5. Commandes de vérification

```sh
cargo test -p pico-aidv          # moteur pur
cargo test -p pico-aidv-run      # façade (nécessite git et bwrap pour les tests d'exécution)
cargo test -p pico-tools --test git_ops
cargo test -p pico-tools --test sandbox
cargo test -p pico-store --test missions
cargo test -p picochili --test aidv_cli
cargo test -p picochili --test aidv_e2e
cargo test -p picochili --test aidv_telegram
cargo test -p pico-gateway
cargo test -p picochili --test aidv_chat
cargo test -p picochili --test aidv_wire
cargo test -p picochili --test aidv_chat_cli
cargo run -p pico-aidv-run --example aidv_demo        # démo manuelle (MissionService + run_ticket)
cargo run -p pico-aidv-run --example aidv_auto_demo   # démo auto complète (auto_* + LlmCoder + Do parallèle), exit 0 si Verified
```

Référence : RFC [`docs/picochili-aidv-v1.md`](picochili-aidv-v1.md).