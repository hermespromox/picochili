//! Integration tests of **parallel Do by waves**: ready tickets executed
//! in parallel via threads (one worktree per ticket), journal serialized in the
//! main thread, mission-level evidences on the integrated SHA then verify.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    CheckResult, Contract, Criterion, MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::auto::checks_from_contract;
use pico_aidv_run::coder::{CoderContext, CoderReport, TicketCoder};
use pico_aidv_run::{MissionService, ServiceConfig, ServiceError};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const M: &str = "M18";

struct Fixture {
    _repo: TempDir,
    _wt: TempDir,
    _store: TempDir,
    worktree_root: PathBuf,
    store_root: PathBuf,
    base: String,
    config: ServiceConfig,
}

impl Fixture {
    fn open(&self) -> MissionService {
        MissionService::open(&self.store_root, self.config.clone()).expect("open service")
    }

    fn worktree(&self, name: &str) -> PathBuf {
        self.worktree_root.join(name)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("launch git");
    assert!(status.success(), "git {args:?} failed");
}

fn fixture() -> Fixture {
    let repo = TempDir::new().unwrap();
    let wt = TempDir::new().unwrap();
    let store = TempDir::new().unwrap();

    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "test@example.com"]);
    git(repo.path(), &["config", "user.name", "Test"]);
    fs::write(repo.path().join("README.md"), "# test repository\n").unwrap();
    git(repo.path(), &["add", "README.md"]);
    git(repo.path(), &["commit", "-q", "-m", "commit initial"]);

    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(repo.path(), git_cfg.clone())
        .head_sha()
        .expect("SHA de base");

    let config = ServiceConfig {
        repo_root: repo.path().to_path_buf(),
        worktree_root: wt.path().to_path_buf(),
        git: git_cfg,
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };

    Fixture {
        worktree_root: wt.path().to_path_buf(),
        store_root: store.path().to_path_buf(),
        base,
        config,
        _repo: repo,
        _wt: wt,
        _store: store,
    }
}

fn contract_with_command(mission_id: &str, command: &str) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test",
        vec![],
        vec![],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "criterion 1".into(),
        }],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "tests check".into(),
            command: Some(command.to_string()),
        }],
    )
    .unwrap()
}

fn ticket(mission_id: &str, id: &str, depends_on: &[&str]) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: mission_id.to_string(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        criteria_ids: vec!["AC-01".into()],
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

/// Opens the Ask then closes it with contract + tickets (mission in phase Do).
fn start_mission(svc: &MissionService, fx: &Fixture, contract: &Contract, tickets: &[Ticket]) {
    svc.open_ask(M, "owner/repo", "owner", &fx.base)
        .expect("open_ask");
    svc.close_ask(M, contract, tickets).expect("close_ask");
}

fn worktree_sha(path: &Path) -> String {
    GitWorkspace::new(path, GitWriteConfig::default())
        .head_sha()
        .expect("head_sha du worktree")
}

/// Fake `Sync` Coder: measures concurrency (atomic counter), sleeps during
/// `implement`, writes one file per ticket (`T1` → `a.txt`, `T2` → `b.txt`) —
/// or writes nothing in failure mode (`write_files = false`) — and journals its
/// appels `(ticket_id, attempt, feedback)`.
struct FakeParallelCoder {
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    calls: Mutex<Vec<(String, u32, Option<String>)>>,
    write_files: bool,
    delay: Duration,
}

impl FakeParallelCoder {
    fn writing() -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            write_files: true,
            delay: Duration::from_millis(150),
        }
    }

    fn not_writing() -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            write_files: false,
            delay: Duration::from_millis(50),
        }
    }

    fn max_concurrent(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }

    fn calls(&self) -> Vec<(String, u32, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl TicketCoder for FakeParallelCoder {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        // Concurrency counter: incremented before the critical section, max
        // observed via `fetch_max`, decremented on exit.
        let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(current, Ordering::SeqCst);
        self.calls.lock().unwrap().push((
            ctx.ticket_id.clone(),
            ctx.attempt,
            ctx.feedback.clone(),
        ));

        thread::sleep(self.delay);

        let outcome = (|| -> Result<(), String> {
            if !self.write_files {
                return Ok(());
            }
            let file = match ctx.ticket_id.as_str() {
                "T1" => "a.txt",
                "T2" => "b.txt",
                other => return Err(format!("unexpected ticket: {other}")),
            };
            fs::write(ctx.worktree.join(file), format!("content {file}\n"))
                .map_err(|e| e.to_string())
        })();

        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        outcome.map(|_| CoderReport {
            summary: format!("ticket {} tentative {}", ctx.ticket_id, ctx.attempt),
        })
    }
}

#[test]
fn deux_tickets_independants_executes_en_parallele_en_une_vague() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt || test -f b.txt");
    let t1 = ticket(M, "T1", &[]);
    let t2 = ticket(M, "T2", &[]);
    start_mission(&svc, &fx, &contract, &[t1, t2]);

    let coder = FakeParallelCoder::writing();
    let outcome = svc
        .auto_run_tickets_parallel(M, &coder, 1)
        .expect("auto_run_tickets_parallel");

    assert_eq!(outcome.waves.len(), 1, "T1 and T2 must fit in one wave");
    let wave = &outcome.waves[0];
    assert_eq!(wave.ticket_ids.len(), 2);
    assert_eq!(wave.ticket_ids, vec!["T1".to_string(), "T2".to_string()]);
    assert!(wave.accepted.contains(&"T1".to_string()));
    assert!(wave.accepted.contains(&"T2".to_string()));
    assert!(wave.failed.is_empty());
    assert!(wave.blocked.is_empty());

    assert!(
        coder.max_concurrent() >= 2,
        "both tickets must execute in parallel (max observed {})",
        coder.max_concurrent()
    );
    assert_eq!(coder.calls().len(), 2);

    assert!(outcome.final_sha.is_some());
    assert_eq!(outcome.next_step, Some(NextStep::Verified));
    assert!(outcome.verified);
    assert!(outcome.report_text.contains(M));

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    assert!(rec
        .tickets
        .iter()
        .all(|t| t.state == TicketState::Accepted && t.attempt == 1));
    assert!(fx.worktree("M18-T1").join("a.txt").is_file());
    assert!(fx.worktree("M18-T2").join("b.txt").is_file());
}

#[test]
fn chaine_t2_depend_de_t1_deux_vagues_et_herite_de_a_txt() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt");
    let t1 = ticket(M, "T1", &[]);
    let t2 = ticket(M, "T2", &["T1"]);
    start_mission(&svc, &fx, &contract, &[t1, t2]);

    let coder = FakeParallelCoder::writing();
    let outcome = svc
        .auto_run_tickets_parallel(M, &coder, 1)
        .expect("auto_run_tickets_parallel");

    assert_eq!(outcome.waves.len(), 2, "T1 puis T2 : deux vagues");
    assert_eq!(outcome.waves[0].ticket_ids, vec!["T1".to_string()]);
    assert_eq!(outcome.waves[0].accepted, vec!["T1".to_string()]);
    assert_eq!(outcome.waves[1].ticket_ids, vec!["T2".to_string()]);
    assert_eq!(outcome.waves[1].accepted, vec!["T2".to_string()]);

    let wt1 = fx.worktree("M18-T1");
    let wt2 = fx.worktree("M18-T2");
    let sha1 = worktree_sha(&wt1);
    let sha2 = worktree_sha(&wt2);
    assert_ne!(sha1, sha2);
    // T2 indeed started from T1's SHA: a.txt is present in its worktree.
    assert!(
        wt2.join("a.txt").is_file(),
        "T2 worktree must contain a.txt inherited from T1"
    );
    assert!(wt2.join("b.txt").is_file());

    assert_eq!(outcome.final_sha, Some(sha2));
    assert_eq!(outcome.next_step, Some(NextStep::Verified));
    assert!(outcome.verified);

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    assert!(rec
        .tickets
        .iter()
        .all(|t| t.state == TicketState::Accepted));
}

#[test]
fn echec_borne_deux_vagues_puis_ready_sans_verification() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f missing.txt");
    let t = ticket(M, "T1", &[]);
    start_mission(&svc, &fx, &contract, &[t]);

    let coder = FakeParallelCoder::not_writing();
    let outcome = svc
        .auto_run_tickets_parallel(M, &coder, 2)
        .expect("auto_run_tickets_parallel");

    assert_eq!(outcome.waves.len(), 2, "max_attempts=2 → deux vagues");
    for wave in &outcome.waves {
        assert_eq!(wave.ticket_ids, vec!["T1".to_string()]);
        assert!(wave.accepted.is_empty());
        assert_eq!(wave.failed, vec!["T1".to_string()]);
        assert!(wave.blocked.is_empty());
    }

    let calls = coder.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1, 1);
    assert_eq!(calls[0].2, None);
    assert_eq!(calls[1].1, 2);
    let feedback = calls[1].2.as_ref().expect("feedback on attempt 2");
    assert!(
        feedback.contains("tests:"),
        "expected feedback with check_id, found {feedback:?}"
    );

    assert!(outcome.final_sha.is_none());
    assert!(outcome.next_step.is_none());
    assert!(!outcome.verified);
    assert!(!outcome.report_text.is_empty());
    assert!(outcome.report_text.contains(M));

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.tickets[0].state, TicketState::Ready);
    assert_eq!(rec.tickets[0].attempt, 2);
    assert!(rec.evidences.iter().all(|ev| ev.ticket_id.is_some()));
}

#[test]
fn phase_ask_sans_contrat_est_un_protocole() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "owner/repo", "owner", &fx.base)
        .expect("open_ask");
    let coder = FakeParallelCoder::writing();

    let err = svc
        .auto_run_tickets_parallel(M, &coder, 1)
        .expect_err("an Ask mission must be refused");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );
    assert!(coder.calls().is_empty());
}

#[test]
fn max_attempts_zero_est_un_protocole() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt");
    let t = ticket(M, "T1", &[]);
    start_mission(&svc, &fx, &contract, &[t]);
    let coder = FakeParallelCoder::writing();

    let err = svc
        .auto_run_tickets_parallel(M, &coder, 0)
        .expect_err("max_attempts=0 must fail");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );
    assert!(coder.calls().is_empty());
    assert!(
        !fx.worktree("M18-T1").exists(),
        "no worktree must be created"
    );
}

#[test]
fn tous_tickets_deja_accepted_zero_vague_puis_verifie() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt");
    let t = ticket(M, "T1", &[]);
    start_mission(&svc, &fx, &contract, &[t]);

    // The ticket is accepted outside the parallel loop: the mission stays in Do.
    let wt = fx.worktree("M18-T1");
    let coder = FakeParallelCoder::writing();
    let checks = checks_from_contract(&contract);
    let accepted = svc
        .run_ticket_with_coder(
            M,
            "T1",
            &format!("aidv-{M}-T1"),
            &wt,
            &fx.base,
            &checks,
            &coder,
            1,
        )
        .expect("run_ticket_with_coder");
    assert!(accepted.passed);
    assert_eq!(accepted.ticket_state, TicketState::Accepted);

    let outcome = svc
        .auto_run_tickets_parallel(M, &coder, 1)
        .expect("auto_run_tickets_parallel");

    assert!(outcome.waves.is_empty(), "no wave if everything is already accepted");
    assert_eq!(coder.calls().len(), 1, "Coder is not called again");
    assert!(outcome.final_sha.is_some());
    assert_eq!(outcome.next_step, Some(NextStep::Verified));
    assert!(outcome.verified);

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    assert_eq!(rec.tickets[0].state, TicketState::Accepted);
}

#[test]
fn preuves_mission_level_journalisees_sur_le_sha_final() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt");
    let t = ticket(M, "T1", &[]);
    start_mission(&svc, &fx, &contract, &[t]);
    let coder = FakeParallelCoder::writing();

    let outcome = svc
        .auto_run_tickets_parallel(M, &coder, 1)
        .expect("auto_run_tickets_parallel");
    let endal_sha = outcome.final_sha.clone().expect("SHA endal");

    // Full reload from the journal (replay).
    let rec = svc.load(M).unwrap();
    let mission_evidences: Vec<_> = rec
        .evidences
        .iter()
        .filter(|ev| ev.ticket_id.is_none())
        .collect();
    assert_eq!(
        mission_evidences.len(),
        checks_from_contract(&contract).len(),
        "one mission-level evidence per check"
    );
    let ev = mission_evidences[0];
    assert_eq!(ev.mission_id, M);
    assert_eq!(ev.sha, endal_sha);
    assert_eq!(ev.result, CheckResult::Passed);
    assert_eq!(ev.check_id, "tests");
    assert_eq!(ev.criteria_ids, vec!["AC-01".to_string()]);
    assert_eq!(ev.contract_revision, 1);
    assert_eq!(ev.artifact_ref, format!("log://{}", ev.id));
    assert!(ev.timestamp.starts_with("unix:"));

    // Mission-level evidences are distinct from the ticket's.
    assert!(rec
        .evidences
        .iter()
        .any(|e| e.ticket_id.as_deref() == Some("T1")));
    assert_ne!(
        ev.id,
        rec.evidences
            .iter()
            .find(|e| e.ticket_id.is_some())
            .unwrap()
            .id
    );
}