//! Deterministic AIDV protocol engine (Ask → Itemize → Do → Verify).
//!
//! This crate makes NO network calls, does not read a clock and does not talk
//! to any model: it only contains data contracts, verifiable state transitions
//! and the associated decisions. Everything else (channels, sub-agents,
//! execution) lives in the other crates of the workspace and calls this engine.
//!
//! Core invariants (PicoChili AIDV RFC spec v1.0):
//! - no project write until the contract has been answered (Ask);
//! - Itemize is only crossed with a valid graph and every criterion covered;
//! - evidence is tied to (contract revision, candidate SHA, check);
//! - any candidate modification invalidates final evidence;
//! - the journal is the source of truth: replaying it yields the same state.

#![forbid(unsafe_code)]

pub mod contract;
pub mod graph;
pub mod journal;
pub mod model;
pub mod state;
pub mod verify;

pub use model::{
    Actor, CheckResult, Contract, CriteriaId, Criterion, Decision, Event, EventKind, Evidence,
    MissionId, MissionMode, MissionPhase, MissionRecord, MissionState, RequiredCheck, Ticket,
    TicketId, TicketState,
};
