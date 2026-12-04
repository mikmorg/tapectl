//! The `--json` shapes the retire family shares.

use super::impacts::RetireImpact;

/// The `--json` shape for ONE piece of remaining-coverage evidence,
/// written once so `volume retire`, `unit mark-tape-only` and
/// `volume compact-finish` cannot drift (issue #99 wired all three).
///
/// `kind` and `deposited_at` are ADDITIVE (issue #73): `last_verified`
/// keeps its meaning and stays `null` for a warehouse deposit, which has
/// never been verified and never will be. A consumer that folded
/// `deposited_at` into `last_verified` would be asserting a verification
/// that did not happen.
pub(crate) fn evidence_json(e: &crate::policy::evidence::CoverageEvidence) -> serde_json::Value {
    serde_json::json!({
        "volume": e.volume_label,
        "kind": match e.kind {
            crate::policy::evidence::EvidenceKind::Tape => "tape",
            crate::policy::evidence::EvidenceKind::WarehouseDeposit => "warehouse_deposit",
        },
        "last_verified": e.last_verified,
        "deposited_at": e.deposited_at,
        "location": e.location,
    })
}

pub(crate) fn retire_impacts_json(impacts: &[RetireImpact]) -> Vec<serde_json::Value> {
    impacts
        .iter()
        .map(|impact| {
            let evidence: Vec<serde_json::Value> =
                impact.evidence.iter().map(evidence_json).collect();
            let now = chrono::Utc::now().naive_utc();
            let evidence_summary =
                crate::policy::evidence::describe(&impact.unit_name, &impact.evidence, now);
            // `last_copy_versions` is ADDITIVE (issue #147) and is the ONLY
            // field that answers the Tier-3 question. `remaining_copies`
            // keeps its meaning exactly -- a per-unit count across any
            // snapshot -- and deliberately cannot be read as the tier: a
            // unit can show 2 there and still be losing the last copy of
            // v2 (issue #153), and show 0 there while this retirement
            // removes nothing at all.
            let last_copy_versions: Vec<i64> = impact
                .at_stake
                .iter()
                .filter(|v| v.copies_after == 0)
                .map(|v| v.version)
                .collect();
            serde_json::json!({
                "unit": impact.unit_name,
                "status": impact.unit_status,
                "remaining_copies": impact.other_copies,
                "last_copy_versions": last_copy_versions,
                "evidence": evidence,
                "evidence_summary": evidence_summary,
            })
        })
        .collect()
}

/// The JSON object `volume_retire` emits to stdout when the Tier-2 consent
/// gate refuses. Split out from the call site so its shape — in
/// particular, that `reason` carries the actual refusal text — is
/// directly testable without capturing stdout (issue #38 / H12: "a JSON
/// consumer must be able to see the refusal reason, not just a non-zero
/// exit").
pub(crate) fn retire_refusal_json(
    label: &str,
    impacts: &[RetireImpact],
    at_risk: &[String],
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({
        "volume": label,
        "affected_units": retire_impacts_json(impacts),
        "at_risk_units": at_risk,
        "consent": "refused",
        "reason": reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_json_carries_the_volume_and_the_reason() {
        // Change 3's explicit requirement: a JSON consumer must be
        // able to see WHY retirement was refused, not just observe a
        // non-zero exit. Tests the exact function the refusal branch
        // calls, so production and test share one code path -- no
        // stdout capture needed to prove the object's shape.
        let impacts = vec![RetireImpact {
            unit_name: "unitA".to_string(),
            unit_status: "active".to_string(),
            other_copies: 0,
            evidence: vec![],
            at_stake: vec![],
        }];
        let at_risk = vec!["unitA".to_string()];
        let reason = "retire volume \"L6-0001\" refused: non-interactive session with no \
                       confirmation given — refusing rather than assuming consent \
                       (re-run with --yes to proceed)";
        let json = retire_refusal_json("L6-0001", &impacts, &at_risk, reason);

        assert_eq!(json["volume"], "L6-0001");
        assert_eq!(json["consent"], "refused");
        assert_eq!(json["reason"], reason);
        assert_eq!(json["at_risk_units"][0], "unitA");
        assert_eq!(json["affected_units"][0]["unit"], "unitA");
        assert_eq!(json["affected_units"][0]["remaining_copies"], 0);
    }
}
