# Mode AIDV — design produit (vagues 6c–7)

Complète la RFC (`docs/picochili-aidv-v1.md`) avec ce qui a été demandé explicitement :
un **mode** que l'on active, dont le **parcours principal est une conversation naturelle**
après `/AIDV` (les commandes techniques restent des raccourcis explicites), **un modèle
par phase, par conversation**, et un **Do parallèle par sous-agents**.

Statut par élément : ✅ implémenté · 🚧 en cours (stub ou branchement partiel) · 🗓️ prévu (spec seule).

## 1. Activation du mode (/AIDV)

- `/aidv` **sans argument** (Telegram) : bascule directe en mode AIDV pour le triplet
  `(owner, chat, dépôt)` — **aucun travail lancé**. 🚧
- `/aidv off` revient en mode Code ; `/mode aidv` et `/mode code` restent valables
  (équivalents). ✅ `/mode` · 🚧 `/aidv` / `/aidv off`.
- `/mode` (sans argument) affiche dépôt, branche de base, `require_gates`, `worktree_root`,
  modèle par phase, garde-fous, destination des tickets. ✅
- Persistance : `<data_dir>/aidv/mode.json` (map clé `owner|chat|repo` → `"aidv"`/`"code"`). ✅
  Toute lecture absente, tronquée ou illisible retombe sur `code` (fail-safe : aucune
  mission AIDV ouverte par accident).
- En mode AIDV, l'utilisateur **écrit naturellement** : plus aucune commande technique
  n'est obligatoire (§2). En mode Code, rien ne change.
- Un message Telegram et une commande CLI appliquent les mêmes règles (le mode vit dans
  l'état partagé, pas dans un canal).

## 2. Conversation naturelle (/AIDV)

Parcours principal : après `/aidv`, chaque message texte libre fait avancer la mission
courante sans commandes techniques. Implémentation : `crates/picochili/src/aidv_chat.rs`
🚧 (stub posé : machine à états documentée, `detect_intent`, pointeur de mission,
`PhaseModel`, `handle_text` à implémenter).

### 2.1 Scénario typique

```
/aidv                        → mode AIDV activé (aucune mission ouverte)
« Ajoute un export CSV »      → ouvre M… (Ask, modèle `ask`) ; Q1 posée seule
« dans l'onglet exports »     → Q1 enregistrée ; Q2 posée seule
« tous les champs »           → Q2 enregistrée ; contrat rédigé (modèle `ask`) et présenté (G1)
« oui »                       → G1 enregistrée ; brouillon de plan (modèle `itemize`) présenté (G2)
« oui »                       → G2 enregistrée ; exécution auto (LlmCoder + Do parallèle) → avis `verify` (consultatif) → rapport
```

Après le rapport, la mission est `Verified` : le pointeur de conversation est effacé et
le message suivant ouvre une nouvelle mission.

### 2.2 Machine à états

- **Pas de mission active** pour `(owner, chat)` → le texte ouvre une mission (Ask, modèle
  `ask`) ; les questions sont posées **une par une**.
- **Question en attente** → chaque message y répond (`record_answer`). Quand toutes sont
  répondues, le contrat est rédigé (`draft_start`, modèle `ask`) et présenté.
- **Brouillon (contrat ou plan)** → intention détectée sur le texte normalisé (ponctuation
  et accents ignorés en début de message) :
  - `Confirm` (`oui`, `ok`, `d'accord`, `confirme`, `vas-y`, `go`, `yes`, `parfait`…) →
    `confirm_start` : G1 si c'était le contrat (puis brouillon de plan), G2 si c'était le plan.
  - `Reject` (`non`, `no`, `rejette`, `annule`, `stop`, `attends`…) → `reject_start`
    (raison = texte) puis nouveau brouillon.
  - `Other` (tout le reste) → traité comme une révision : le texte est injecté comme
    raison au modèle (`reject_start`), le brouillon est renvoyé.
- **Après G2 (phase `Do`)** → `run_start` : exécution automatique (LlmCoder phase `do` +
  Do parallèle par vagues), puis avis indépendant `verify` (consultatif) et rapport ;
  mission `Verified` → pointeur effacé.
- Pointeur de mission active : `<store_root>/current.json`, clé `owner|chat` → `mission_id`.
- `require_gates = false` → aucune confirmation demandée : le flux enchaîne tout jusqu'à
  l'exécution et le rapport.
- Les raccourcis explicites (`/aidv answer|draft|confirm|reject|run`) restent valables et
  court-circuitent la détection d'intention.

### 2.3 Gates

| Gate | Ce qui est montré | Confirmation naturelle | Raccourci explicite | Effet |
|---|---|---|---|---|
| G1 Ask → Itemize | contrat proposé (objectif, décisions, exclusions, hypothèses, AC-xx, contrôles) | « oui / ok / vas-y / confirme… » (intention `Confirm`) | `/aidv confirm <id>` | `ContractRecorded` + transition `Itemize` |
| G2 Itemize → Do | plan : tickets, liens/dépendances, critères couverts, branche/worktree cible | « oui / ok… » (intention `Confirm`) | `/aidv confirm <id>` | tickets enregistrés + transition `Do` (première écriture de code) |
| Fin Do | diff/branches, preuves par contrôle, avis `verify` | pas de gate utilisateur : Verify est **automatique** après G2 | `/aidv verify <id>` (inspection) | exécution Verify + décision moteur |

- Les brouillons (contrat proposé, plan proposé) ne sont **pas** dans le journal : ils vivent
  dans `<store>/missions/<id>.draft.json`. Seule la confirmation écrit les événements.
- Une révision (`Reject` ou `Other`) renvoie le brouillon au modèle de la phase concernée
  (Ask ou Itemize) avec la raison injectée — compté dans un budget de révisions.

## 3. Modèles par phase, par conversation

Modèles par phase : défauts dans la config picochili (`[aidv.models]`), surcharges par
conversation dans `<data_dir>/aidv/models.json` (clé `owner|chat|repo|phase` →
`"provider/model"`). Précédence : **surcharge conversation → config → défaut** (`[provider]`).

```toml
[aidv]
worktree_root = "<data_dir>/aidv/worktrees"   # défaut
require_gates = true                          # confirmation avant chaque phase

[aidv.models]
ask     = "provider/model"    # questions Ask + rédaction du contrat
itemize = "provider/model"    # découpage en tickets + dépendances
do      = "provider/model"    # Coder (écrit le code dans le worktree)
verify  = "provider/model"    # arbitre indépendant (avis consultatif, revue du diff + preuves)
```

- ✅ Config `[aidv.models]` et résolution par phase (`resolve_phase_model`,
  `apply_phase_model`, `phase_model_label`) : chaque phase construit son runner avec
  l'override `(provider, model)` de sa ligne (`SubAgentSpec::with_model_override` pour
  do/verify, config clonée pour les turns texte) ; `/mode` (`mode_reply`) affiche la
  résolution effectivement utilisée par phase.
- 🗓️ Surcharges par conversation (`models.json`) et commande `/aidv model [phase]
  [provider/model]` (afficher / régler les modèles de la conversation).
- Dans la conversation naturelle, les modèles sont consommés via `PhaseModel::complete(phase,
  prompt)` (production : turn runner par phase ; tests : réponses canées) — un modèle
  distinct reste possible pour Ask, Itemize, Do, Verify.

## 4. Do parallèle par sous-agents

- Un ticket = une branche (`aidv-<mission>-<ticket>`) + un worktree dédié.
- Une **vague** = l'ensemble des tickets prêts (dépendances `Accepted`) au même moment.
  Chaque ticket de la vague est confié à un sous-agent Coder (modèle `do`) **en parallèle**
  (`std::thread` ou pool) : chaque sous-agent travaille exclusivement dans son worktree.
- Le journal de mission reste **un seul écrivain** : après la phase parallèle d'écriture de
  code, la façade sérialise commit → contrôles sandbox → preuves → transitions
  (`Running → Checking → Accepted/Ready`) et le feedback éventuel déclenche la tentative
  suivante (vague de retry bornée).
- Intégration : `base` d'un ticket = SHA de sa (ses) dépendance(s) acceptée(s), sinon
  `base_sha` de la mission ; les vagues s'enchaînent dans l'ordre topologique. Les preuves
  finales sont produites sur le **SHA intégré** (dernier ticket accepté) avant `verify`.
- Déclenchement : ✅ disponible via `/aidv run <id>` ; 🚧 enchaîné automatiquement après
  la confirmation naturelle de G2 (`run_start`).
- Limite v1 assumée : une dépendance multiple = base sur la dernière dépendance acceptée
  (documentée) ; le vrai merge multi-branches viendra dans une version ultérieure.

## 5. Verify

- Modèle `verify` : arbitre indépendant — relit le diff (`diff_stat`), les preuves et les
  critères, puis produit un avis structuré (critères couverts/non couverts, risques).
  ✅ `advisor.rs` (vague 6) produit cet avis ; 🚧 branchement dans la conversation naturelle
  après l'exécution automatique.
- Avis **consultatif** : la décision finale reste celle du **moteur** (`evaluate_mission`
  + `decide`) : un avis « OK » du modèle ne suffit jamais sans preuves valides sur le SHA
  intégré. Plus de gate utilisateur Do → Verify dans le parcours naturel : Verify est
  enchaîné après G2.
- Rapport final : `pico_aidv_run::report::render_text` (état, tickets, décision, livraison) ;
  `/aidv report <id>` et `/aidv verify <id>` restent les commandes d'inspection.

## 6. Commandes (Telegram + CLI, mêmes règles)

```
/aidv                                    # bascule directe en mode AIDV (sans argument) 🚧
/aidv off                                # revenir en mode Code 🚧
/mode [aidv|code]                        # équivalent / affichage complet ✅
/aidv answer <id> <Qn> <texte>           # raccourci explicite : répondre à une question Ask ✅
/aidv draft <id> [demande]               # raccourci explicite : rédiger un brouillon (contrat/plan) ✅
/aidv confirm <id>                       # raccourci explicite : confirmer la gate courante ✅
/aidv reject <id> [raison]               # raccourci explicite : renvoyer le brouillon au modèle ✅
/aidv run <id>                           # raccourci explicite : exécuter les tickets prêts (Do parallèle) ✅
/aidv list|show <id>|tickets <id>|verify <id> [sha]|report <id>    # inspection (lecture seule) ✅
/aidv model [phase] [provider/model]     # afficher / régler les modèles par phase de la conversation 🗓️
```

- Le parcours manuel n'est plus obligatoire : Ask → Itemize → Do → Verify s'effectue par
  messages libres en mode AIDV. `/aidv answer|draft|confirm|reject|run` restent des
  raccourcis explicites toujours valables ; `/aidv list|show|tickets|verify|report` sont
  des commandes d'inspection.
- `/feature <demande>` n'est plus le parcours principal (remplacé par le message libre) ;
  `/aidv model` est prévu (spec), pas encore implémenté.

## 7. Découpage d'implémentation

1. **mode** : `aidv_mode.rs` — ✅ état persistant par `owner|chat|repo`, `/mode [aidv|code]`,
   `mode_reply`, résolution config par phase ; 🚧 `/aidv` (bascule directe), `/aidv off` et
   routage du texte libre vers `aidv_chat` en mode AIDV (Telegram + CLI).
2. **conversation naturelle** (`aidv_chat.rs`) : 🚧 stub posé (`detect_intent`,
   `current_mission`, `PhaseModel`, `handle_text`) ; à implémenter : questions une par une,
   intentions `Confirm`/`Reject`/`Other`, `confirm_start`/`reject_start` (raison injectée),
   enchaînement G2 → `run_start` → avis `verify` → rapport, `require_gates = false`,
   effacement du pointeur après `Verified`.
3. **surcharges modèles par conversation** : 🗓️ `<data_dir>/aidv/models.json` (clé
   `owner|chat|repo|phase` → `provider/model`), précédence surcharge → config → défaut,
   `PhaseModel` branché sur cette précédence, `/aidv model [phase] [provider/model]`.
4. **Do parallèle** : ✅ vagues de tickets prêts, threads par ticket, sérialisation du
   journal, intégration par SHA des dépendances (`auto.rs`, `parallel.rs`, `llmcoders.rs`) ;
   🚧 déclenchement automatique après G2 dans la conversation naturelle.
5. **Verify** : ✅ avis consultatif par modèle (`advisor.rs`), décision du moteur inchangée ;
   🚧 branchement dans la conversation naturelle après l'exécution automatique et rapport.