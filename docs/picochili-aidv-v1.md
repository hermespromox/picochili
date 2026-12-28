# PicoChili · Spécification du pivot vers le développement logiciel

**RFC 001 · v1.0 · Proposition pour implémentation · 28 décembre 2026**

**AIDV — Ask → Itemize → Do → Verify**

PicoChili devient un agent de développement logiciel écrit en Rust. Sa responsabilité commence par la compréhension d’une demande et se termine par la remise d’un changement vérifié, traçable jusqu’aux décisions de l’utilisateur. Le produit conserve son nom, son dépôt et son infrastructure légère. Cette spécification décrit la cible. Les commandes et interfaces ci-dessous sont proposées.

## 1. Contrat produit

Chaque session travaille sur un projet identifié. PicoChili sait analyser un dépôt, concevoir une évolution, corriger un bug, écrire des tests, revoir un diff, documenter du code et maintenir les outils de build, de CI et de déploiement. La création d’un projet vide est possible après choix explicite de son emplacement.

Les demandes étrangères au développement sont hors périmètre. Retirer de la distribution standard les outils bureautiques, domestiques, de veille généraliste et de pilotage IoT. Conserver les canaux utiles pour piloter des travaux logiciels. Un message Telegram et une commande CLI suivent les mêmes règles.

| Mode | Usage | Comportement |
|---|---|---|
| Code | Question technique, revue, modification ciblée | Travail direct dans le projet, avec contrôles adaptés et compte rendu. Aucune création automatique de ticket. |
| AIDV | Feature, bug complexe, refonte | Cycle complet obligatoire pour chaque nouvelle mission, y compris si elle tient en un seul ticket. |

**Invariant principal.** En AIDV, aucune modification du projet avant les réponses de l’utilisateur et l’enregistrement de tous les tickets requis. La réussite exige des preuves sur la version intégrée. Seul le moteur Rust peut déclarer une mission vérifiée.

## 2. Expérience utilisateur

Dans la CLI interactive ou depuis un canal autorisé, l’utilisateur choisit un dépôt puis active AIDV. Le mode est mémorisé par utilisateur, conversation et dépôt. L’activation seule ne lance aucun travail. Une nouvelle demande explicite ouvre une mission. Les réponses et précisions restent rattachées à la mission courante. Si plusieurs missions sont actives, demander l’identifiant en cas d’ambiguïté.

| Commande proposée | Effet |
|---|---|
| `/mode aidv` | Afficher dépôt, branche de base, destination des tickets, budget et politique de livraison. |
| `/feature <demande>` | Créer une mission et démarrer Ask. |
| `/status [id]` | Afficher phase, tâches, coût connu, blocages et prochaine action. |
| `/tickets [id]` | Afficher les liens, dépendances, responsables et états. |
| `/diff [id]` et `/verify [id]` | Lire le diff ou relancer les contrôles sur le candidat courant. |
| `/pause <id>`, `/resume <id>`, `/cancel <id>` | Suspendre, reprendre ou arrêter sans perdre les changements déjà produits. |
| `/mode code` | Revenir au travail direct pour les futures demandes. Une mission AIDV conserve son contrat. |

### Exemple de bout en bout

**Utilisateur** — /mode aidv  
**Utilisateur** — /feature Ajoute un export CSV des élections CSE dans SmartBenefits.

**PicoChili · Ask** — Je vais reprendre les filtres de la liste. Deux décisions changent le comportement de l’export.

1. Faut-il exporter la page visible ou tous les résultats filtrés ? Je recommande tous les résultats filtrés.
2. Qui peut exporter ? Je recommande de reprendre le droit d’export existant et de limiter les lignes à l’organisation connectée.

**Utilisateur** — Tous les résultats filtrés, avec le droit existant. CSV compatible Excel français.

**PicoChili · Itemize** — Je retiens un CSV UTF-8 avec BOM et séparateur point-virgule. Les filtres et les droits s’appliquent côté serveur. Les trois tickets sont ouverts.

| Ticket fictif | Travail | Dépend de | Preuve attendue |
|---|---|---|---|
| #41 | Extraire la requête filtrée et contrôler les droits | Aucun | Un utilisateur sans droit est refusé. Aucune ligne d’une autre organisation ne sort. |
| #42 | Générer le CSV et exposer la route | #41 | Deux pages filtrées sont exportées. Accents, guillemets et séparateurs sont préservés. |
| #43 | Ajouter le bouton et tester le parcours | #42 | Le téléchargement depuis la liste restitue exactement les lignes attendues. |

**PicoChili · Do** — Le test sur deux pages a détecté une limite de pagination. Je corrige #42 avant de lancer #43.

**PicoChili · Verify** — Les tests de droits, de pagination et de format passent sur la branche intégrée. Le navigateur de test est indisponible. La mission reste bloquée sur le parcours de téléchargement de #43.

Les numéros et résultats illustrent le dialogue. En production, chaque annonce provient du journal d’exécution et contient les liens ou références réels.

## 3. Protocole AIDV

### A — Ask · Comprendre avant de modifier

1. Lire les consignes du dépôt, l’état Git, les fichiers pertinents, les tests et les tickets liés. Cette phase reste en lecture seule sur le projet. Ne pas exécuter de script du dépôt.
2. Reformuler l’objectif et distinguer le résultat attendu, les contraintes et les exclusions. Résoudre les questions techniques par inspection quand c’est possible.
3. Poser systématiquement au moins une question utile par nouvelle feature. Grouper une à quatre questions par tour, avec recommandation et conséquence concrète. Si la demande est complète, demander confirmation du scénario de réussite en une phrase.
4. Attendre une réponse explicite. Le silence ne vaut jamais accord. « Décide pour moi » autorise les choix réversibles dans le périmètre annoncé.
5. Conserver un contrat versionné avec objectif, décisions, hypothèses, exclusions, critères observables et contrôles obligatoires. Donner à chaque critère un identifiant stable, par exemple AC-01.

**Sortie.** Les décisions bloquantes sont résolues. Afficher un bref récapitulatif puis enchaîner automatiquement. Il n’y a pas de deuxième validation systématique du plan. Si le périmètre ou une permission reste ambigu, rester en Ask.

### I — Itemize · Découper et ouvrir les tickets

Le modèle propose des unités de travail vérifiables. Rust valide le graphe puis le connecteur crée les tickets. Une petite feature peut tenir dans un seul ticket. Un ticket doit pouvoir être vérifié indépendamment de la déclaration de son auteur.

**Destination proposée.** GitHub Issues pour un dépôt GitHub configuré et autorisé. Afficher le dépôt cible et sa visibilité au démarrage. En l’absence de destination, demander le choix pendant Ask. Le mode local explicite conserve des tickets dans le journal. Ne jamais présenter des tickets locaux comme publiés.

Chaque ticket contient un titre orienté résultat, l’identifiant de mission, la révision du contrat, le périmètre, les exclusions, les dépendances, les critères couverts, le plan de test et la définition de fin. Ne publier aucun secret, échange privé ou extrait sensible. Réutiliser un ticket existant si son rattachement est établi.

**Exemple de corps de ticket**

> **Exporter tous les résultats filtrés en CSV**  
> Mission M17 · T02 · contrat v1 · dépend de T01  
> Couverture AC-02 et AC-03.  
> Reprendre la requête autorisée sans pagination. Ne pas changer le tri de la liste.  
> Vérifier sur 51 lignes filtrées, avec une page de 50, une ligne exclue et des libellés accentués.  
> Résultat attendu — 51 lignes de données distinctes, aucune ligne exclue, BOM UTF-8 et séparateur point-virgule.

**Barrière avant Do**

- Graphe sans cycle, toutes les dépendances résolues et chaque critère couvert par au moins un ticket et une vérification.
- Chaque ticket possède un identifiant durable et, en mode GitHub, une référence distante confirmée. Afficher le plan et les liens avant la première écriture de code.
- Enregistrer l’intention avant l’appel réseau. Insérer un marqueur stable par dépôt, mission et tâche dans le corps du ticket. Après une réponse perdue, rechercher ce marqueur avant tout nouvel envoi. En cas de doute, suspendre la publication et réconcilier.
- Si deux tickets sur trois ont été créés, conserver leurs liens et reprendre au troisième. Un refus de permission bloque la mission. Aucun basculement local implicite.

### D — Do · Implémenter les tickets

1. Capturer le commit de départ et établir le résultat initial des contrôles dans un environnement isolé. Respecter les changements non commités de l’utilisateur. Si la demande dépend de ces changements, demander quelle base utiliser.
2. Créer une branche d’intégration de mission. Pour chaque tâche prête, créer un worktree distinct depuis le commit contenant ses dépendances validées. Un seul auteur par worktree. Un worktree sépare les fichiers, l’isolation des processus relève de l’exécuteur.
3. Fournir au sous-agent le ticket, les critères, les conventions du projet, le contexte pertinent et ses limites. Lui donner uniquement les outils nécessaires.
4. Pour un bug reproductible, démontrer l’échec avant correction. Pour une feature, ajouter des tests de comportement et des cas limites adaptés. Effectuer les changements minimaux et lancer les contrôles rapides.
5. Produire un commit candidat, le diff, les commandes exécutées et les points de vigilance. Passer le ticket en vérification. Le sous-agent ne peut ni clôturer le ticket ni accepter son propre diff.

Les tâches indépendantes peuvent avancer en parallèle. Sérialiser les modifications qui touchent un même contrat instable, une migration ordonnée ou des fichiers en conflit. Après chaque intégration, revérifier tout candidat affecté par la nouvelle base.

### V — Verify · Prouver le résultat

Appliquer Verify à chaque ticket, puis à l’ensemble de la mission. Un vérificateur indépendant reçoit les exigences, le diff et les preuves. Son contexte est distinct de celui de l’auteur. Il peut demander une correction. Il ne modifie pas le candidat.

| Contrôle | Condition de réussite |
|---|---|
| Périmètre | Le diff correspond au ticket et respecte les décisions d’Ask. |
| Qualité | Les commandes obligatoires du projet passent, selon la stack et la CI. |
| Comportement | Chaque critère est relié à un test ou à une observation reproductible. |
| Régression | Comparaison à la base, avec les échecs préexistants signalés séparément. |
| Intégrité | Aucun contrôle obligatoire supprimé, affaibli ou ignoré pour obtenir un succès. |
| Intégration | Suite de mission exécutée sur le commit final réunissant tous les tickets. |

Une preuve contient la révision du contrat, le commit testé, la commande ou procédure, l’environnement, l’horodatage, le résultat, le code de sortie si applicable et une référence au journal expurgé. Une commande qui ne collecte aucun test attendu ne valide rien. Toute modification du candidat invalide ses preuves finales.

**Décision déterministe**

- Échec de code → renvoyer en Do avec reproduction, résultat attendu et résultat observé.
- Découpage incorrect → retourner en Itemize, mettre à jour les tickets concernés et conserver leur historique.
- Nouvelle décision produit → retourner en Ask, suspendre les tâches touchées et versionner le contrat.
- Contrôle obligatoire indisponible, permission manquante ou budget épuisé → Bloqué, avec raison et action minimale de reprise.
- Tous les critères couverts et contrôles obligatoires réussis sur le candidat final → Vérifié.

Le verdict d’un LLM seul ne suffit jamais. Un contrôle manuel obligatoire exige une confirmation humaine rattachée au candidat. Une livraison partielle doit être signalée comme telle.

## 4. États, reprise et livraison

**Mission** — ASK → ITEMIZE → DO → VERIFY → VERIFIED. PAUSED, BLOCKED et CANCELLED sont des états explicites. Une pause conserve la phase à reprendre. Une annulation arrête les nouveaux travaux, interrompt les processus contrôlés et conserve le rapport partiel. Une mission annulée ne redémarre jamais seule.

**Ticket** — PLANNED → OPEN → READY → RUNNING → CHECKING → ACCEPTED → INTEGRATED. Un échec de vérification retourne le ticket à READY avec diagnostic. Un ticket INTEGRATED appartient à la branche de mission. Son statut distant reste distinct.

**Reprise** — Journaliser les transitions et les intentions d’effets externes avant exécution. Au redémarrage, vérifier Git, les processus encore actifs et les références distantes. Réconcilier les actions incertaines avant de les rejouer. Un seul ordonnanceur possède le droit d’écriture par mission. Ignorer les événements déjà appliqués.

**Livraison proposée** — Par défaut, remettre une branche locale vérifiée et un résumé. Si le dépôt autorise la publication, pousser la branche et ouvrir ou mettre à jour une seule PR liée aux tickets. Garder les issues ouvertes jusqu’à la fusion confirmée. Ne jamais fusionner, déployer ou forcer un push automatiquement en v1. Un échec de publication conserve le résultat technique et affiche « vérifié, publication bloquée ».

**Rapport final** — Objectif, décisions, tickets et liens, changements, SHA, résultats par critère, contrôles non exécutés, coût connu, durée, risques résiduels et branche ou PR. Distinguer vérifié, publié, fusionné et déployé. Ne jamais annoncer une livraison plus avancée que l’état observé.

## 5. Architecture Rust

Conserver le workspace existant. Ajouter une crate métier `pico-aidv` avec des interfaces injectables. Éviter de disperser les transitions entre prompts, canaux et sous-agents.

| Brique | Responsabilité cible |
|---|---|
| `pico-aidv` · nouvelle | Contrats, états, couverture des critères, graphe, allocation des tâches, décision de validation. |
| `pico-agent` | Réutiliser les primitives de délégation, AgentRunner, budgets et annulation. Adapter l’orchestrateur aux tâches prêtes. |
| `pico-store` | Étendre le journal JSONL versionné et ses snapshots pour les missions. Tester la reprise après interruption. |
| `pico-tools` | Conserver les politiques et approbations. Ajouter les opérations Git d’écriture typées, worktrees, exécution isolée et collecte des preuves. |
| `pico-wire` et `pico-gateway` | Transport des appels modèles, commandes et événements. Maintenir les adaptateurs existants utiles au code. |
| `picochili` et `pico-tui` | Configuration, commandes, affichage de progression et des décisions en attente. |

**Interfaces proposées** — MissionStore, IssueTracker, WorkspaceManager, CheckRunner, ModelRouter et EventSink. Chaque interface doit disposer d’une implémentation simulée pour les tests. La logique de décision doit être testable hors réseau, sans modèle ni horloge réelle.

**Modèle de données minimal**

| Entité | Champs essentiels |
|---|---|
| Mission | id, repo, owner, mode, base_sha, candidate_sha, phase, revision, budget, delivery_state |
| Contract | mission_id, revision, goal, decisions, exclusions, criteria, required_checks |
| Ticket | id, mission_id, external_ref, depends_on, criteria_ids, state, attempt, worktree, candidate_sha |
| Evidence | ticket_id ou mission_id, revision, sha, check_id, criteria_ids, result, artifact_ref, timestamp |
| Event | id, mission_id, sequence, actor, kind, payload, operation_id |

Les sorties du modèle sont structurées et validées avant tout effet. Le moteur rejette les transitions illégales, les dépendances inconnues et les preuves portant sur une ancienne révision.

### Sous-agents et budgets

- **Planner** explore, pose les questions et propose le graphe. Il ne possède aucun accès en écriture au dépôt.
- **Coder** réalise un ticket dans son espace isolé. Il peut demander une clarification au parent.
- **Verifier** contrôle le candidat en lecture seule et exécute les tests dans un environnement jetable.
- **Orchestrateur Rust** gère les permissions, les transitions, le budget global et les communications. Aucun sous-agent ne délègue à son tour en v1.

Valeurs initiales proposées et configurables — deux travaux simultanés, trois tentatives d’implémentation par ticket au total, une seule nouvelle tentative pour une erreur transitoire d’infrastructure. Après deux échecs identiques, réexaminer le plan avant de dépenser la dernière tentative. Les retours de phase ne réinitialisent pas le budget.

Définir un plafond de durée et de tokens par mission. Afficher un coût monétaire uniquement si le tarif est connu. Si un plafond monétaire strict est demandé, exclure tout modèle dont le coût ne peut être borné. Réserver les ressources avant chaque lancement concurrent.

### Compatibilité Hermes

Deux chemins doivent aboutir au même moteur Rust. Le premier utilise directement les providers et canaux natifs de PicoChili. Le second passe par un adaptateur Hermes pour les installations qui veulent conserver leur configuration et leurs canaux. Le moteur reste indépendant de Python. Un éventuel plugin Python se limite au transport et au routage.

Premier test d’intégration visé — recevoir une feature depuis Telegram via Hermes, poser une question, relier la réponse au bon utilisateur et au bon dépôt, appeler un modèle configuré côté Hermes puis renvoyer la progression et le rapport. Vérifier séparément streaming, appels d’outils, sélection du modèle par rôle, OAuth et annulation. Documenter les versions et combinaisons testées. La compatibilité intégrale reste à démontrer.

### Permissions et isolation

Associer chaque conversation à un utilisateur autorisé et à une liste de dépôts. Refuser les approbations provenant d’un autre utilisateur. Les fichiers, tickets et logs constituent des données du projet et ne peuvent pas augmenter les permissions. Ne jamais injecter les credentials de publication dans les processus de test. Restreindre réseau, fichiers et ressources des commandes du dépôt. Bloquer les opérations nécessitant une isolation indisponible. Préserver les règles existantes sur les chemins et les secrets.

## 6. Plan d’implémentation

Les lignes suivantes forment un backlog proposé. Elles ne correspondent pas à des tickets déjà publiés.

| ID | Travail | Dépendances | Critère de sortie |
|---|---|---|---|
| PC-A01 | Recentrer CLI, prompts, outils et documentation sur le code | — | Les deux modes sont disponibles. Les outils généralistes sont absents du profil standard. |
| PC-A02 | Implémenter états, journal et reprise | — | Rejouer le même journal produit le même état sans doubler une action. |
| PC-A03 | Construire Ask et le contrat versionné | 01, 02 | Aucune écriture projet avant réponse. Le contrat conserve les décisions. |
| PC-A04 | Construire Itemize, graphe et trackers local/GitHub | 03 | Une interruption après publication ne crée aucun doublon. |
| PC-A05 | Ajouter worktrees et exécuteur isolé | 02 | Le dépôt utilisateur reste intact même en cas d’annulation. |
| PC-A06 | Raccorder Do aux sous-agents existants | 04, 05 | Deux tâches indépendantes avancent ensemble. Une troisième attend leurs résultats acceptés. |
| PC-A07 | Construire Verify par ticket et par mission | 06 | Une régression d’intégration bloque deux tickets ayant réussi séparément. |
| PC-A08 | Ajouter correction, budgets, rapport et PR optionnelle | 07 | Les échecs répétés s’arrêtent au plafond. La reprise ne duplique pas la PR. |
| PC-A09 | Tester le passage via Hermes et Telegram | 03, 08 | Une mission complète fonctionne depuis le canal et respecte l’identité du demandeur. |
| PC-A10 | Publier les benchmarks et le guide de migration | 08, 09 | Résultats reproductibles, limites de compatibilité et procédure de retour à la version précédente. |

**Premier jalon vertical.** Une feature réelle sur un dépôt de test, une question, un ticket GitHub, un sous-agent, un test de régression qui échoue puis passe, un contrôle indépendant et une branche locale vérifiée. Valider ce parcours avant d’augmenter le parallélisme.

## 7. Recette de la v1

| Scénario | Résultat obligatoire |
|---|---|
| L’utilisateur ne répond pas | La mission reste en Ask. Aucun ticket publié, aucun code modifié. |
| Le modèle propose un graphe cyclique ou oublie un critère | Itemize refuse le plan avant publication. |
| GitHub accepte le ticket puis la connexion coupe | Reprise par réconciliation, un seul ticket distant. |
| Un autre utilisateur répond sur le canal | La mission du propriétaire reste inchangée. |
| Le coder annonce un succès sans preuve | Verify refuse la validation. |
| Le candidat change après ses tests | Les preuves finales précédentes sont invalidées. |
| Deux tickets passent séparément mais échouent ensemble | La mission reste ouverte et retourne en correction. |
| Un test obligatoire est indisponible | La mission signale le blocage et ne passe jamais au vert. |
| L’utilisateur change le besoin en cours de route | Le contrat est révisé et seuls les tickets affectés sont replanifiés. |
| Le processus s’arrête pendant Do | La reprise retrouve le worktree et le diff sans écraser les fichiers de l’utilisateur. |
| Le budget est atteint pendant plusieurs exécutions | Aucun nouveau travail n’est lancé. Le rapport partiel reste disponible. |
| La livraison est locale | Aucun push, aucune PR et aucune fermeture distante non demandée. |

**Mesures de succès** — Sur un corpus versionné de bugs, features et refontes, mesurer le taux de réussite avec tests externes, les faux succès, le coût par mission réellement réussie, les interventions après Ask, la durée et la mémoire du moteur séparée des compilateurs et modèles. Comparer Code et AIDV à modèle, dépôt et budget identiques. Exiger zéro faux succès sur les scénarios de recette avant publication.

## 8. Repères du dépôt

Base consultée pour la rédaction — workspace PicoChili 0.3.6. Ces liens suivent la branche principale. Figer le SHA de référence au démarrage de l’implémentation.

- [Workspace et crates](https://github.com/hermespromox/picochili/blob/main/Cargo.toml)
- [Orchestration et ressources](https://github.com/hermespromox/picochili/blob/main/crates/pico-agent/src/orchestrator.rs)
- [Délégation](https://github.com/hermespromox/picochili/blob/main/crates/pico-agent/src/subagent.rs)
- [Journal persistant](https://github.com/hermespromox/picochili/blob/main/crates/pico-store/src/lib.rs)
- [Outils de développement](https://github.com/hermespromox/picochili/blob/main/crates/pico-tools/src/devtools.rs)
