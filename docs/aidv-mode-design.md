# Mode AIDV — design produit (vague 6c)

Complète la RFC (`docs/picochili-aidv-v1.md`) avec ce qui a été demandé explicitement :
un **mode** que l'on active, avec **un modèle par phase**, une **confirmation à chaque
passage d'étape**, et un **Do parallèle par sous-agents**.

## 1. Activation du mode

- `/mode aidv` : active le mode AIDV pour le triplet `(utilisateur, conversation, dépôt)`.
  **L'activation seule ne lance aucun travail.**
- `/mode code` : revient au travail direct ; une mission AIDV en cours garde son contrat.
- `/mode` : affiche dépôt, branche de base, modèle par phase, garde-fous, destination des
  tickets.
- Persistance : `<data_dir>/aidv/mode.json` (map clé `owner|chat|repo` → `"aidv"`/`"code"`).
- En mode AIDV, toute nouvelle demande (`/feature <demande>` ou message texte hors commande)
  ouvre une mission et **doit** suivre Ask → Itemize → Do → Verify : le LLM ne « répond »
  plus directement, il pense en phases et pose ses questions / propose son plan.
- Un message Telegram et une commande CLI appliquent les mêmes règles (le mode vit dans
  l'état partagé, pas dans un canal).

## 2. Un modèle par phase

Configuration (config picochili, surchargeable par dépôt ; absent = modèle par défaut) :

```toml
[aidv]
worktree_root = "<data_dir>/aidv/worktrees"   # défaut
require_gates = true                          # confirmation avant chaque phase

[aidv.models]
ask     = "provider/model"    # questions Ask + rédaction du contrat
itemize = "provider/model"    # découpage en tickets + dépendances
do      = "provider/model"    # Coder (écrit le code dans le worktree)
verify  = "provider/model"    # arbitre indépendant (revue du diff + preuves)
```

- Chaque phase construit son runner avec l'override `(provider, model)` de sa ligne
  (`SubAgentSpec::with_model_override` pour do/verify, config clonée pour les turns texte).
- `/mode` affiche la résolution effectivement utilisée par phase (override ou défaut).

## 3. Confirmation à chaque passage de phase (« gates »)

Chaque transition de phase est **proposée** puis **confirmée** par l'utilisateur :

| Gate | Ce qui est montré | Confirmation | Effet |
|---|---|---|---|
| G1 Ask → Itemize | contrat proposé (objectif, décisions, exclusions, hypothèses, AC-xx, contrôles) | `/aidv confirm <id>` | `ContractRecorded` + transition `Itemize` |
| G2 Itemize → Do | plan : tickets, liens/dépendances, critères couverts, branche/worktree cible | `/aidv confirm <id>` | tickets enregistrés + transition `Do` (première écriture de code) |
| G3 Do → Verify | diff/branches, preuves par contrôle, tentatives Coder | `/aidv confirm <id>` puis `/aidv verify <id>` (ou auto si `require_gates=false`) | exécution Verify + décision |

- Les brouillons (contrat proposé, plan proposé) ne sont **pas** dans le journal : ils vivent
  dans `<store>/missions/<id>.draft.json`. Seule la confirmation écrit les événements.
- `/aidv reject <id> [raison]` renvoie le brouillon au modèle de la phase concernée (Ask ou
  Itemize) pour révision — compté dans un budget de révisions.
- Les réponses Ask restent `/aidv answer <id> <Qn> <texte>` ; quand toutes sont répondues, le
  modèle `ask` rédige le contrat et le système présente Gate G1.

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
- Limite v1 assumée : une dépendance multiple = base sur la dernière dépendance acceptée
  (documentée) ; le vrai merge multi-branches viendra dans une version ultérieure.

## 5. Verify

- Modèle `verify` : arbitre indépendant — relit le diff (`diff_stat`), les preuves et les
  critères, puis produit un avis structuré (critères couverts/non couverts, risques).
- La décision finale reste celle du **moteur** (`evaluate_mission` + `decide`) : un avis
  « OK » du modèle ne suffit jamais sans preuves valides sur le SHA intégré.
- Rapport final : `pico_aidv_run::report::render_text` (état, tickets, décision, livraison).

## 6. Commandes (Telegram + CLI, mêmes règles)

```
/mode [aidv|code]                       # activer / afficher le mode
/feature <demande>                      # ouvrir une mission AIDV (Ask)
/aidv answer <id> <Qn> <texte>          # répondre à une question Ask
/aidv confirm <id>                      # passer la gate courante
/aidv reject <id> [raison]              # renvoyer le brouillon au modèle
/aidv go <id>                           # (mode sans gates) enchaîner sans confirmations
/aidv run <id>                          # exécuter les tickets prêts (Do parallèle)
/aidv verify <id>                       # lancer Verify + rapport
/aidv stop|resume <id>                  # suspendre / reprendre
/aidv list|show <id>|tickets <id>|report <id>
```

## 7. Découpage d'implémentation

1. **mode** : `aidv_mode.rs` (état persistant par owner/chat/repo + résolution modèles par
   phase) + `/mode` (Telegram) + `picochili aidv mode` (CLI).
2. **gates** : `ask_flow` scindé (`record_contract`, `record_tickets`) + brouillons
   `.draft.json` + `/aidv confirm|reject`.
3. **Do parallèle** : vagues de tickets prêts, threads par ticket, sérialisation journal,
   intégration par SHA des dépendances.
4. **Verify modèle** : runner `verify` + avis structuré + rapport.