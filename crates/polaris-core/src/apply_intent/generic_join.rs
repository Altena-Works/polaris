//! Exact canonical joins shared by host owners; no filesystem permission is granted here.
use super::{
    ApplyContextV1, ApplyEvidenceV1, ApplyIntentDescriptorV1, ApplyInventoryV1,
    CanonicalApplyEvidence, InspectedApplyIntentV1,
};
use crate::management_effect::{
    ManagementEffectEventV1, ManagementEffectScopeV1, ManagementEffectSnapshotV1,
    ManagementEffectStateV1, ManagementInventoryIdV1, ManagementPermissionScopeV1,
    ManagementRewindDispositionV1, PrepareManagementEffectV1, VerifiedManagementEffectEventV1,
};
#[derive(Debug, thiserror::Error)]
pub(crate) enum GenericJoinError {
    #[error(transparent)]
    Intent(#[from] super::ApplyIntentError),
    #[error("apply intent and management event do not match")]
    Mismatch,
}
pub(crate) fn management_request(
    descriptor: &ApplyIntentDescriptorV1,
) -> Result<PrepareManagementEffectV1, GenericJoinError> {
    descriptor.canonical_bytes()?;
    let (inventory, session, generation, revision) =
        match (&descriptor.inventory_id, &descriptor.context) {
            (
                ApplyInventoryV1::C12,
                ApplyContextV1::Participation {
                    base_generation,
                    target_generation,
                    ..
                },
            ) => ("C12", None, *base_generation, *target_generation),
            (
                ApplyInventoryV1::D27,
                ApplyContextV1::Session {
                    session_binding,
                    base_epoch,
                    consume_target_revision,
                    ..
                },
            ) => (
                "D27",
                Some(*session_binding),
                *base_epoch,
                *consume_target_revision,
            ),
            _ => return Err(GenericJoinError::Mismatch),
        };
    Ok(PrepareManagementEffectV1 {
        operation_id: descriptor.management_operation_id,
        inventory: ManagementInventoryIdV1::parse(inventory).expect("fixed inventory"),
        scope: ManagementEffectScopeV1 {
            project: descriptor.project_binding,
            session,
            generation,
            revision,
            permission: ManagementPermissionScopeV1::Project,
            account_binding: None,
        },
        request_hash: descriptor.descriptor_hash()?,
        rewind: ManagementRewindDispositionV1::IrreversibleLocal,
    })
}

pub(crate) fn verify_generic_join(
    intent: &InspectedApplyIntentV1,
    snapshot: &ManagementEffectSnapshotV1,
    verified: &VerifiedManagementEffectEventV1,
) -> Result<(), GenericJoinError> {
    #[cfg(windows)]
    intent.verify_windows_snapshot()?;
    let expected_request = management_request(intent.descriptor())?;
    if snapshot.request != expected_request
        || verified.event.operation_id() != expected_request.operation_id
    {
        return Err(GenericJoinError::Mismatch);
    }
    if intent.latest().phase == crate::apply_intent::ApplyPhaseV1::Prepared {
        if verified.event
            == (ManagementEffectEventV1::Prepared {
                request: expected_request,
            })
            && snapshot.state == ManagementEffectStateV1::Prepared
            && snapshot.last_sequence == verified.evidence.sequence
        {
            return Ok(());
        }
        return Err(GenericJoinError::Mismatch);
    }
    let evidence = intent
        .generations
        .iter()
        .rev()
        .find_map(|record| {
            record
                .generation
                .evidence
                .generic_evidence()
                .map(|triple| (&record.generation.evidence, triple))
        })
        .ok_or(GenericJoinError::Mismatch)?;
    if evidence.1
        != (
            verified.evidence.generation,
            verified.evidence.event_hash,
            verified.evidence.sequence,
        )
        || snapshot.last_sequence != verified.evidence.sequence
    {
        return Err(GenericJoinError::Mismatch);
    }
    let operation_id = expected_request.operation_id;
    let (event, state) = match evidence.0 {
        ApplyEvidenceV1::RecoveryPrepared { .. } => (
            ManagementEffectEventV1::Prepared {
                request: expected_request,
            },
            ManagementEffectStateV1::Prepared,
        ),
        ApplyEvidenceV1::EffectStarted { .. } => (
            ManagementEffectEventV1::EffectStarted { operation_id },
            ManagementEffectStateV1::EffectStarted,
        ),
        ApplyEvidenceV1::Denied { reason, .. } => (
            ManagementEffectEventV1::Denied {
                operation_id,
                reason: *reason,
            },
            ManagementEffectStateV1::Denied { reason: *reason },
        ),
        ApplyEvidenceV1::AbandonedBeforeEffect {
            generic_denial_reason: Some(reason),
            ..
        } => (
            ManagementEffectEventV1::Denied {
                operation_id,
                reason: *reason,
            },
            ManagementEffectStateV1::Denied { reason: *reason },
        ),
        ApplyEvidenceV1::OutcomeUnknown { reason, .. } => (
            ManagementEffectEventV1::OutcomeUnknown {
                operation_id,
                reason: *reason,
            },
            ManagementEffectStateV1::OutcomeUnknown { reason: *reason },
        ),
        ApplyEvidenceV1::Completed { readback_hash, .. } => (
            ManagementEffectEventV1::Completed {
                operation_id,
                evidence_hash: *readback_hash,
            },
            ManagementEffectStateV1::Completed {
                evidence_hash: *readback_hash,
            },
        ),
        ApplyEvidenceV1::ReconciledAbandon { readback_hash, .. } => (
            ManagementEffectEventV1::ReconciledAbandon {
                operation_id,
                evidence_hash: *readback_hash,
            },
            ManagementEffectStateV1::ReconciledAbandon {
                evidence_hash: *readback_hash,
            },
        ),
        _ => return Err(GenericJoinError::Mismatch),
    };
    if verified.event != event || snapshot.state != state {
        return Err(GenericJoinError::Mismatch);
    }
    Ok(())
}
