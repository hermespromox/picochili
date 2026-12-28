//! Machine à états AIDV : quelles transitions sont légales, quelles sont
//! rejetées. Le moteur « rejette les transitions illégales » (spec §5).

use crate::model::{MissionMode, MissionPhase, MissionState, TicketState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionError {
    /// Transition non prévue par le protocole.
    Illegal { from: String, to: String },
    /// État terminal : plus aucune sortie.
    Terminal { from: String },
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransitionError::Illegal { from, to } => {
                write!(f, "transition illégale: {from} -> {to}")
            }
            TransitionError::Terminal { from } => write!(f, "état terminal: {from}"),
        }
    }
}

impl std::error::Error for TransitionError {}

impl MissionState {
    /// Phase courante (pour Paused/Blocked/Cancelled : la phase conservée).
    pub fn phase(&self) -> MissionPhase {
        match self {
            MissionState::Ask => MissionPhase::Ask,
            MissionState::Itemize => MissionPhase::Itemize,
            MissionState::Do => MissionPhase::Do,
            MissionState::Verify => MissionPhase::Verify,
            MissionState::Verified => MissionPhase::Verified,
            MissionState::Paused(p) | MissionState::Cancelled(p) => *p,
            MissionState::Blocked { phase, .. } => *phase,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, MissionState::Verified | MissionState::Cancelled(_))
    }

    /// En cours d'exécution (et non suspendu, bloqué, annulé ou terminé).
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            MissionState::Ask
                | MissionState::Itemize
                | MissionState::Do
                | MissionState::Verify
        )
    }
}

impl TicketState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, TicketState::Integrated | TicketState::Cancelled)
    }
}

/// Le mode Code est-il soumis à l'invariant Ask → Itemize ? Non : aucune
/// création automatique de ticket (spec §1).
pub fn mode_requires_contract(mode: MissionMode) -> bool {
    matches!(mode, MissionMode::Aidv)
}

/// Une écriture dans le dépôt n'est possible qu'en phase Do active.
/// Ask est en lecture seule ; Verify est en lecture seule ; tout état non-actif
/// (pause, blocage, annulation, terminé) interdit les écritures.
pub fn writes_allowed(state: &MissionState) -> bool {
    matches!(state, MissionState::Do)
}

/// Vérifie une transition de mission. Retourne `Ok(())` si elle est légale.
pub fn check_mission_transition(from: &MissionState, to: &MissionState) -> Result<(), TransitionError> {
    if from == to {
        return Err(TransitionError::Illegal {
            from: format!("{from:?}"),
            to: format!("{to:?}"),
        });
    }
    if from.is_terminal() {
        return Err(TransitionError::Terminal {
            from: format!("{from:?}"),
        });
    }

    let allowed = match from {
        MissionState::Verified | MissionState::Cancelled(_) => false,
        MissionState::Ask => matches!(
            to,
            MissionState::Itemize
                | MissionState::Paused(MissionPhase::Ask)
                | MissionState::Blocked { phase: MissionPhase::Ask, .. }
                | MissionState::Cancelled(MissionPhase::Ask)
        ),
        MissionState::Itemize => matches!(
            to,
            MissionState::Ask
                | MissionState::Do
                | MissionState::Paused(MissionPhase::Itemize)
                | MissionState::Blocked { phase: MissionPhase::Itemize, .. }
                | MissionState::Cancelled(MissionPhase::Itemize)
        ),
        MissionState::Do => matches!(
            to,
            MissionState::Verify
                | MissionState::Ask
                | MissionState::Itemize
                | MissionState::Paused(MissionPhase::Do)
                | MissionState::Blocked { phase: MissionPhase::Do, .. }
                | MissionState::Cancelled(MissionPhase::Do)
        ),
        MissionState::Verify => matches!(
            to,
            MissionState::Do
                | MissionState::Itemize
                | MissionState::Ask
                | MissionState::Verified
                | MissionState::Paused(MissionPhase::Verify)
                | MissionState::Blocked { phase: MissionPhase::Verify, .. }
                | MissionState::Cancelled(MissionPhase::Verify)
        ),
        MissionState::Paused(p) => {
            matches!(
                to,
                MissionState::Blocked { .. } | MissionState::Cancelled(_)
            ) && to.phase() == *p
                || *to == phase_state(*p)
        }
        MissionState::Blocked { phase: p, .. } => {
            *to == phase_state(*p) || matches!(to, MissionState::Cancelled(q) if q == p)
        }
    };

    if allowed {
        Ok(())
    } else {
        Err(TransitionError::Illegal {
            from: format!("{from:?}"),
            to: format!("{to:?}"),
        })
    }
}

/// État actif correspondant à une phase de reprise.
fn phase_state(p: MissionPhase) -> MissionState {
    match p {
        MissionPhase::Ask => MissionState::Ask,
        MissionPhase::Itemize => MissionState::Itemize,
        MissionPhase::Do => MissionState::Do,
        MissionPhase::Verify => MissionState::Verify,
        MissionPhase::Verified => MissionState::Verified,
    }
}

/// Vérifie une transition de ticket.
pub fn check_ticket_transition(from: &TicketState, to: &TicketState) -> Result<(), TransitionError> {
    if from == to {
        return Err(TransitionError::Illegal {
            from: format!("{from:?}"),
            to: format!("{to:?}"),
        });
    }
    if from.is_terminal() {
        return Err(TransitionError::Terminal {
            from: format!("{from:?}"),
        });
    }

    let allowed = match from {
        TicketState::Planned => matches!(
            to,
            TicketState::Open | TicketState::Blocked { .. } | TicketState::Cancelled
        ),
        TicketState::Open => matches!(
            to,
            TicketState::Ready | TicketState::Blocked { .. } | TicketState::Cancelled
        ),
        TicketState::Ready => matches!(
            to,
            TicketState::Running | TicketState::Blocked { .. } | TicketState::Cancelled
        ),
        TicketState::Running => matches!(
            to,
            TicketState::Checking | TicketState::Blocked { .. } | TicketState::Cancelled
        ),
        TicketState::Checking => matches!(
            to,
            TicketState::Accepted
                | TicketState::Ready
                | TicketState::Blocked { .. }
                | TicketState::Cancelled
        ),
        TicketState::Accepted => matches!(
            to,
            TicketState::Integrated
                | TicketState::Ready
                | TicketState::Blocked { .. }
                | TicketState::Cancelled
        ),
        TicketState::Blocked { .. } => matches!(to, TicketState::Ready | TicketState::Cancelled),
        TicketState::Integrated | TicketState::Cancelled => false,
    };

    if allowed {
        Ok(())
    } else {
        Err(TransitionError::Illegal {
            from: format!("{from:?}"),
            to: format!("{to:?}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mission_nominal_flow_is_legal() {
        assert!(check_mission_transition(&MissionState::Ask, &MissionState::Itemize).is_ok());
        assert!(check_mission_transition(&MissionState::Itemize, &MissionState::Do).is_ok());
        assert!(check_mission_transition(&MissionState::Do, &MissionState::Verify).is_ok());
        assert!(check_mission_transition(&MissionState::Verify, &MissionState::Verified).is_ok());
    }

    #[test]
    fn mission_skipping_phases_is_illegal() {
        assert!(check_mission_transition(&MissionState::Ask, &MissionState::Do).is_err());
        assert!(check_mission_transition(&MissionState::Ask, &MissionState::Verified).is_err());
        assert!(check_mission_transition(&MissionState::Itemize, &MissionState::Verify).is_err());
    }

    #[test]
    fn verify_can_bounce_back_per_decision_table() {
        assert!(check_mission_transition(&MissionState::Verify, &MissionState::Do).is_ok());
        assert!(check_mission_transition(&MissionState::Verify, &MissionState::Itemize).is_ok());
        assert!(check_mission_transition(&MissionState::Verify, &MissionState::Ask).is_ok());
    }

    #[test]
    fn pause_resume_keeps_phase() {
        let paused = MissionState::Paused(MissionPhase::Do);
        assert!(check_mission_transition(&MissionState::Do, &paused).is_ok());
        assert!(check_mission_transition(&paused, &MissionState::Do).is_ok());
        // Reprendre dans la mauvaise phase est illégal.
        assert!(check_mission_transition(&paused, &MissionState::Itemize).is_err());
        // Pause pendant un état déjà suspendu : illégal.
        assert!(check_mission_transition(&paused, &paused).is_err());
    }

    #[test]
    fn blocked_resumes_only_its_phase() {
        let blocked = MissionState::Blocked {
            phase: MissionPhase::Verify,
            reason: "contrôle indisponible".into(),
        };
        assert!(check_mission_transition(&MissionState::Verify, &blocked).is_ok());
        assert!(check_mission_transition(&blocked, &MissionState::Verify).is_ok());
        assert!(check_mission_transition(&blocked, &MissionState::Do).is_err());
        assert!(check_mission_transition(&blocked, &MissionState::Cancelled(MissionPhase::Verify)).is_ok());
    }

    #[test]
    fn verified_and_cancelled_are_terminal() {
        assert!(check_mission_transition(&MissionState::Verified, &MissionState::Do).is_err());
        assert!(check_mission_transition(&MissionState::Verified, &MissionState::Cancelled(MissionPhase::Verified)).is_err());
        assert!(check_mission_transition(&MissionState::Cancelled(MissionPhase::Do), &MissionState::Do).is_err());
    }

    #[test]
    fn ticket_nominal_and_bounce_transitions() {
        assert!(check_ticket_transition(&TicketState::Planned, &TicketState::Open).is_ok());
        assert!(check_ticket_transition(&TicketState::Open, &TicketState::Ready).is_ok());
        assert!(check_ticket_transition(&TicketState::Ready, &TicketState::Running).is_ok());
        assert!(check_ticket_transition(&TicketState::Running, &TicketState::Checking).is_ok());
        assert!(check_ticket_transition(&TicketState::Checking, &TicketState::Accepted).is_ok());
        assert!(check_ticket_transition(&TicketState::Accepted, &TicketState::Integrated).is_ok());
        // Échec de vérification : retour à Ready.
        assert!(check_ticket_transition(&TicketState::Checking, &TicketState::Ready).is_ok());
        // Échec d'intégration : retour à Ready (recette §7).
        assert!(check_ticket_transition(&TicketState::Accepted, &TicketState::Ready).is_ok());
    }

    #[test]
    fn ticket_illegal_and_terminal() {
        assert!(check_ticket_transition(&TicketState::Planned, &TicketState::Running).is_err());
        assert!(check_ticket_transition(&TicketState::Running, &TicketState::Open).is_err());
        assert!(check_ticket_transition(&TicketState::Integrated, &TicketState::Running).is_err());
        assert!(check_ticket_transition(&TicketState::Cancelled, &TicketState::Ready).is_err());
        let blocked = TicketState::Blocked { reason: "x".into() };
        assert!(check_ticket_transition(&TicketState::Running, &blocked).is_ok());
        assert!(check_ticket_transition(&blocked, &TicketState::Ready).is_ok());
    }

    #[test]
    fn writes_allowed_only_in_active_do() {
        assert!(writes_allowed(&MissionState::Do));
        assert!(!writes_allowed(&MissionState::Ask));
        assert!(!writes_allowed(&MissionState::Verify));
        assert!(!writes_allowed(&MissionState::Paused(MissionPhase::Do)));
        assert!(!writes_allowed(&MissionState::Blocked {
            phase: MissionPhase::Do,
            reason: "budget".into()
        }));
        assert!(!writes_allowed(&MissionState::Verified));
    }
}