//! Tests d'intégration du journal persistant des missions AIDV.
//!
//! Toutes les écritures se font dans un `tempfile::tempdir()` ; aucun test ne
//! touche au répertoire de stock réel du projet.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use pico_aidv::contract::new_contract;
use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{
    Actor, Contract, Criterion, Event, EventKind, MissionMode, MissionPhase, MissionState,
    RequiredCheck,
};
use pico_store::missions::{validate_mission_id, MissionStore, RepairReport};
use pico_store::StoreError;
use tempfile::tempdir;

/// Contrat minimal valide pour une mission (révision 1).
fn minimal_contract(mission_id: &str) -> Contract {
    new_contract(
        mission_id,
        "objectif de test",
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![Criterion {
            id: "AC-01".into(),
            text: "critère de test".into(),
        }],
        vec![RequiredCheck {
            id: "chk-1".into(),
            description: "contrôle de test".into(),
            command: None,
        }],
    )
    .expect("contrat minimal valide")
}

fn created(mission_id: &str) -> Event {
    Event {
        id: 1,
        mission_id: mission_id.into(),
        sequence: 1,
        actor: Actor::User("alice".into()),
        kind: EventKind::MissionCreated {
            repo: "picohermes".into(),
            owner: "alice".into(),
            mode: MissionMode::Aidv,
            base_sha: "0123456789abcdef".into(),
        },
        operation_id: None,
    }
}

fn transitioned(mission_id: &str, sequence: u64, to: MissionState) -> Event {
    Event {
        id: sequence,
        mission_id: mission_id.into(),
        sequence,
        actor: Actor::Engine,
        kind: EventKind::MissionTransitioned { to },
        operation_id: None,
    }
}

fn contract_recorded(mission_id: &str, sequence: u64) -> Event {
    Event {
        id: sequence,
        mission_id: mission_id.into(),
        sequence,
        actor: Actor::Agent("aidv".into()),
        kind: EventKind::ContractRecorded {
            contract: minimal_contract(mission_id),
        },
        operation_id: None,
    }
}

/// Journal complet et valide : Ask → Itemize → contrat → Do → Verify → Verified.
fn complete_mission_events(mission_id: &str) -> Vec<Event> {
    vec![
        created(mission_id),
        transitioned(mission_id, 2, MissionState::Itemize),
        contract_recorded(mission_id, 3),
        transitioned(mission_id, 4, MissionState::Do),
        transitioned(mission_id, 5, MissionState::Verify),
        transitioned(mission_id, 6, MissionState::Verified),
    ]
}

fn write_lines(path: &Path, events: &[Event]) {
    let mut content = String::new();
    for event in events {
        content.push_str(&serde_json::to_string(event).expect("sérialisation"));
        content.push('\n');
    }
    fs::write(path, content).expect("écriture du journal");
}

fn assert_corruption<T: std::fmt::Debug>(result: Result<T, StoreError>) {
    match result {
        Err(StoreError::Corruption(_)) => {}
        other => panic!("attendu StoreError::Corruption, obtenu {other:?}"),
    }
}

#[test]
fn validate_mission_id_accepte_les_identifiants_valides() {
    for id in [
        "m",
        "mission-1",
        "Mission_2",
        "ABCdef0123456789_-",
        &"a".repeat(64),
    ] {
        assert!(validate_mission_id(id).is_ok(), "id valide refusé: {id:?}");
    }
}

#[test]
fn validate_mission_id_refuse_les_identifiants_invalides() {
    let trop_long = "a".repeat(65);
    for id in [
        "",
        "../x",
        "a/b",
        "a b",
        "a.b",
        "é",
        "mission-é",
        "a\\b",
        "a\0b",
        trop_long.as_str(),
    ] {
        match validate_mission_id(id) {
            Err(StoreError::InvalidInput(_)) => {}
            other => panic!("id invalide accepté ou mauvaise erreur: {id:?} -> {other:?}"),
        }
    }
}

#[test]
fn open_cree_le_repertoire_missions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("journal");
    let store = MissionStore::open(&root).unwrap();
    assert_eq!(store.root(), root.as_path());
    assert!(root.join("missions").is_dir());
    // Idempotent : réouvrir ne casse rien.
    let store2 = MissionStore::open(&root).unwrap();
    assert!(store2.root().join("missions").is_dir());
}

#[test]
fn mission_path_pointe_vers_le_fichier_jsonl() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let path = store.mission_path("mission-1").unwrap();
    assert_eq!(path, tmp.path().join("missions").join("mission-1.jsonl"));
    assert_eq!(
        store.mission_path("mission-1").unwrap(),
        store.mission_path("mission-1").unwrap()
    );
}

#[test]
fn mission_path_refuse_la_traversee_de_chemin() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    for id in ["../x", "a/b", "..", ".", ""] {
        match store.mission_path(id) {
            Err(StoreError::InvalidInput(_)) => {}
            other => panic!("chemin accepté pour {id:?}: {other:?}"),
        }
    }
}

#[test]
fn append_mission_created_puis_load() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let event = created("m1");

    let outcome = store.append(event.clone()).unwrap();
    assert_eq!(outcome, AppendOutcome::Appended);

    let loaded = store.load("m1").unwrap();
    assert_eq!(loaded, vec![event]);
    assert_eq!(loaded.len(), 1);
}

#[test]
fn append_operation_id_duplique_est_ignore_sans_modifier_le_fichier() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();

    let mut first = created("m1");
    first.operation_id = Some("op-1".into());
    assert_eq!(store.append(first).unwrap(), AppendOutcome::Appended);

    let path = store.mission_path("m1").unwrap();
    let size_before = fs::metadata(&path).unwrap().len();

    // L'événement idempotent porte la séquence suivante mais le même
    // operation_id : le moteur répond DuplicateIgnored sans rien écrire.
    let mut second = transitioned("m1", 2, MissionState::Itemize);
    second.operation_id = Some("op-1".into());
    assert_eq!(store.append(second).unwrap(), AppendOutcome::DuplicateIgnored);

    let size_after = fs::metadata(&path).unwrap().len();
    assert_eq!(size_before, size_after);
    assert_eq!(store.load("m1").unwrap().len(), 1);
}

#[test]
fn append_saut_de_sequence_renvoie_corruption() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    store.append(created("m1")).unwrap();

    // Séquence 3 alors que la prochaine attendue est 2.
    let skip = transitioned("m1", 3, MissionState::Itemize);
    assert_corruption(store.append(skip));

    // Le journal n'a pas été modifié.
    assert_eq!(store.load("m1").unwrap().len(), 1);
}

#[test]
fn append_mission_id_invalide_est_refuse() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let mut event = created("m1");
    event.mission_id = "../evade".into();
    assert!(matches!(store.append(event), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.load("../evade"), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.replay("../evade"), Err(StoreError::InvalidInput(_))));
    assert!(matches!(store.repair("../evade"), Err(StoreError::InvalidInput(_))));
}

#[test]
fn torn_tail_sans_newline_est_ignore_au_chargement() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let event = created("m1");
    store.append(event.clone()).unwrap();

    let path = store.mission_path("m1").unwrap();
    {
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"id\":2").unwrap();
        file.sync_all().unwrap();
    }

    // Le torn tail est ignoré : seul l'événement complet est chargé.
    assert_eq!(store.load("m1").unwrap(), vec![event]);
    // Le rejeu fonctionne également sans le torn tail.
    assert_eq!(store.replay("m1").unwrap().id, "m1");
}

#[test]
fn repair_tronque_le_torn_tail_et_permet_le_rejeu() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    for event in complete_mission_events("m1") {
        store.append(event).unwrap();
    }

    let path = store.mission_path("m1").unwrap();
    let clean_len = fs::metadata(&path).unwrap().len();
    open_append(&path, b"{\"id\":7,\"mission_id\":\"m1\",\"seq");
    let torn_len = fs::metadata(&path).unwrap().len();
    assert!(torn_len > clean_len);

    let report = store.repair("m1").unwrap();
    assert_eq!(
        report,
        RepairReport {
            events_kept: 6,
            bytes_truncated: torn_len - clean_len,
        }
    );
    assert!(report.bytes_truncated > 0);

    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len(), clean_len as usize);
    assert_eq!(bytes.last().copied(), Some(b'\n'));

    // Toutes les lignes restantes sont des événements valides.
    let content = String::from_utf8(bytes).unwrap();
    assert_eq!(content.lines().count(), 6);
    for line in content.lines() {
        let parsed: Event = serde_json::from_str(line).unwrap();
        assert_eq!(parsed.mission_id, "m1");
    }

    let record = store.replay("m1").unwrap();
    assert_eq!(record.state, MissionState::Verified);
    assert_eq!(record.last_sequence, 6);
}

#[test]
fn repair_sans_rien_a_reparer_ne_tronque_rien() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    store.append(created("m1")).unwrap();

    let path = store.mission_path("m1").unwrap();
    let len_before = fs::metadata(&path).unwrap().len();
    let report = store.repair("m1").unwrap();
    assert_eq!(
        report,
        RepairReport {
            events_kept: 1,
            bytes_truncated: 0,
        }
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), len_before);
}

#[test]
fn repair_tronque_une_ligne_complete_invalide_en_fin() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let event = created("m1");
    store.append(event.clone()).unwrap();

    let path = store.mission_path("m1").unwrap();
    let clean_len = fs::metadata(&path).unwrap().len();
    open_append(&path, b"pas du json\n");

    // Au chargement, une ligne complète invalide est une corruption.
    assert_corruption(store.load("m1"));

    let report = store.repair("m1").unwrap();
    assert_eq!(report.events_kept, 1);
    assert_eq!(report.bytes_truncated, b"pas du json\n".len() as u64);
    assert_eq!(fs::metadata(&path).unwrap().len(), clean_len);
    assert_eq!(store.load("m1").unwrap(), vec![event]);
}

#[test]
fn ligne_vide_intercalee_est_une_corruption() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let path = store.mission_path("m1").unwrap();
    let mut content = serde_json::to_string(&created("m1")).unwrap();
    content.push_str("\n\n");
    fs::write(&path, content).unwrap();

    assert_corruption(store.load("m1"));
}

#[test]
fn load_fichier_absent_renvoie_un_journal_vide() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    assert!(store.load("absente").unwrap().is_empty());
}

#[test]
fn replay_mission_complete_aboutit_a_verified() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    for event in complete_mission_events("m1") {
        assert_eq!(store.append(event).unwrap(), AppendOutcome::Appended);
    }

    let record = store.replay("m1").unwrap();
    assert_eq!(record.id, "m1");
    assert_eq!(record.mode, MissionMode::Aidv);
    assert_eq!(record.state, MissionState::Verified);
    assert_eq!(record.last_sequence, 6);
    assert!(record.contract.is_some());
    assert_eq!(record.contract.as_ref().unwrap().revision, 1);

    // Rejouer deux fois produit un record identique.
    let again = store.replay("m1").unwrap();
    assert_eq!(record, again);
}

#[test]
fn replay_fichier_absent_renvoie_corruption() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    assert_corruption(store.replay("absente"));
}

#[test]
fn replay_sequence_corrompue_renvoie_corruption() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let path = store.mission_path("m1").unwrap();

    // Édition manuelle : saut de séquence (1 puis 3).
    let mut events = vec![created("m1"), transitioned("m1", 2, MissionState::Itemize)];
    events[1].sequence = 5;
    events[1].id = 5;
    write_lines(&path, &events);

    assert_corruption(store.replay("m1"));
}

#[test]
fn replay_transition_illegale_renvoie_corruption() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    let path = store.mission_path("m1").unwrap();

    // Ask → Do est illégal.
    let events = vec![created("m1"), transitioned("m1", 2, MissionState::Do)];
    write_lines(&path, &events);

    assert_corruption(store.replay("m1"));
}

#[test]
fn repair_sur_fichier_absent_renvoie_rapport_zero() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    assert_eq!(
        store.repair("absente").unwrap(),
        RepairReport {
            events_kept: 0,
            bytes_truncated: 0,
        }
    );
    // Le répertoire de fichier n'a pas été créé pour autant.
    assert!(!store.mission_path("absente").unwrap().exists());
}

#[test]
fn list_missions_est_triee_et_ignore_les_autres_fichiers() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    for id in ["mission-b", "mission-a", "mission-c"] {
        store.append(created(id)).unwrap();
    }
    // Fichiers parasites qui ne sont pas des journaux de mission.
    let dir = tmp.path().join("missions");
    fs::write(dir.join("notes.txt"), "pas une mission").unwrap();
    fs::write(dir.join("sans-extension"), "rien").unwrap();
    fs::create_dir(dir.join("dossier.jsonl")).unwrap();

    let ids = store.list_missions().unwrap();
    assert_eq!(ids, vec!["mission-a", "mission-b", "mission-c"]);
}

#[test]
fn list_missions_repertoire_absent_renvoie_vide() {
    let tmp = tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    fs::remove_dir_all(tmp.path().join("missions")).unwrap();
    assert!(store.list_missions().unwrap().is_empty());
}

#[test]
fn reprise_apres_interruption_sur_disque() {
    // Simulation : mission en cours, crash (torn tail), nouvelle ouverture du
    // store, réparation puis reprise de l'écriture.
    let tmp = tempdir().unwrap();
    let mission_id = "reprise-1";

    {
        let store = MissionStore::open(tmp.path()).unwrap();
        store.append(created(mission_id)).unwrap();
        store
            .append(transitioned(mission_id, 2, MissionState::Itemize))
            .unwrap();
        store.append(contract_recorded(mission_id, 3)).unwrap();
        let path = store.mission_path(mission_id).unwrap();
        open_append(&path, b"{\"id\":4,\"mission_id\":");
    }

    let store = MissionStore::open(tmp.path()).unwrap();
    assert_eq!(store.load(mission_id).unwrap().len(), 3);
    let report = store.repair(mission_id).unwrap();
    assert_eq!(report.events_kept, 3);
    assert!(report.bytes_truncated > 0);

    // Reprise : le moteur accepte la suite exacte.
    assert_eq!(
        store.append(transitioned(mission_id, 4, MissionState::Do)).unwrap(),
        AppendOutcome::Appended
    );
    let record = store.replay(mission_id).unwrap();
    assert_eq!(record.state, MissionState::Do);
    assert_eq!(record.last_sequence, 4);
    assert_eq!(record.evidences.len(), 0);
    assert_eq!(record.tickets.len(), 0);
    // La phase pause reste cohérente avec le modèle importé.
    assert_eq!(MissionPhase::Do, record.state.phase());
}

fn open_append(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}