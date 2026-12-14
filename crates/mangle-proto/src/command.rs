//! Rust mirror of the replicated `Command` envelope
//! (`proto/mangle/command.proto`, see DISTRIBUTED_PLAN.md §3.1).
//!
//! The generated protobuf types are the wire form; these owned types carry
//! internal `mangle_common::Value` tuples and are what the state machine
//! (`ProgramStore::apply`) consumes. Conversions in both directions keep
//! the two forms in lockstep.

use anyhow::{Result, anyhow};

use mangle_common::Value as MValue;

use crate::pb::mangle as pb;
use pb::__buffa::oneof::command::Payload;

/// One replicated command. Applying the same command sequence to two
/// stores must produce identical state and identical apply outcomes.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Mutate(MutateCommand),
    LoadProgram(LoadProgramCommand),
    DeleteProgram(DeleteProgramCommand),
    Noop,
}

/// Inserts and/or retracts of facts in one program, applied atomically
/// (one IDB recompute per command).
#[derive(Clone, Debug, PartialEq)]
pub struct MutateCommand {
    pub program: String,
    pub ops: Vec<MutationOp>,
    /// Leader-resolved evaluation time (nanos since Unix epoch) for
    /// `fn:time:now` during this command's IDB recompute. Proposed by
    /// the leader, replicated in the command, so every node derives the
    /// same facts. `0` = unset (the applying node uses its local clock;
    /// pre-upgrade log entries replay with old semantics).
    pub eval_time: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationOpKind {
    Insert,
    Retract,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MutationOp {
    pub kind: MutationOpKind,
    pub relation: String,
    pub tuple: Vec<MValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadProgramCommand {
    pub name: String,
    pub source: String,
    /// Leader-resolved evaluation time (see [`MutateCommand::eval_time`]).
    pub eval_time: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeleteProgramCommand {
    pub name: String,
}

/// The outcome of applying one [`Command`] to the state machine — the
/// `R` (AppDataResponse) of the replicated protocol. Deterministic: the
/// same command against the same state yields the same outcome on every
/// node.
#[derive(Clone, Debug, PartialEq)]
pub enum ApplyOutcome {
    /// Facts were inserted/retracted. Ops that changed nothing (duplicate
    /// inserts, retracts of absent facts, duplicates within the command)
    /// count as skipped.
    Mutated { num_applied: u64, num_skipped: u64 },
    /// A program was loaded (or re-loaded with new source).
    Loaded { name: String, predicates: Vec<String> },
    /// A program was deleted.
    Deleted,
    /// A no-op (commit barrier for strong reads).
    Noop,
}

/// The response of applying one command: either the deterministic
/// outcome, or a deterministic error message (a command that fails on
/// the leader fails identically on every follower).
pub type ApplyResult = Result<ApplyOutcome, String>;

// --- Snapshot mirrors (§3.6) ---------------------------------------------

/// Mirror of `SnapshotLedgerEntry`.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotLedgerEntry {
    pub relation: String,
    pub tuple: Vec<MValue>,
}

/// Mirror of `SnapshotLedger`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapshotLedger {
    pub replicated: Vec<SnapshotLedgerEntry>,
    pub retracted: Vec<SnapshotLedgerEntry>,
}

/// Mirror of `SnapshotProgram`.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotProgram {
    pub name: String,
    pub source: String,
    pub ledger: SnapshotLedger,
}

/// Mirror of `Snapshot`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub programs: Vec<SnapshotProgram>,
    /// Evaluation time of the last applied command. Used when restoring:
    /// IDB is recomputed on restore, and programs calling `fn:time:now`
    /// must be re-derived with this time to match the pre-snapshot state.
    pub last_eval_time: i64,
}

impl Snapshot {
    pub fn to_proto(&self) -> pb::Snapshot {
        pb::Snapshot {
            programs: self
                .programs
                .iter()
                .map(|p| pb::SnapshotProgram {
                    name: p.name.clone(),
                    source: p.source.clone(),
                    ledger: ::buffa::MessageField::some(ledger_to_proto(&p.ledger)),
                    ..Default::default()
                })
                .collect(),
            last_eval_time: self.last_eval_time,
            ..Default::default()
        }
    }

    pub fn from_proto(s: &pb::Snapshot) -> Result<Self> {
        Ok(Self {
            programs: s
                .programs
                .iter()
                .map(|p| {
                    Ok(SnapshotProgram {
                        name: p.name.to_string(),
                        source: p.source.to_string(),
                        ledger: p
                            .ledger
                            .as_option()
                            .map(ledger_from_proto)
                            .transpose()?
                            .unwrap_or_default(),
                    })
                })
                .collect::<Result<_>>()?,
            last_eval_time: s.last_eval_time,
        })
    }
}

fn ledger_to_proto(l: &SnapshotLedger) -> pb::SnapshotLedger {
    fn entries(entries: &[SnapshotLedgerEntry]) -> Vec<pb::SnapshotLedgerEntry> {
        entries
            .iter()
            .map(|e| pb::SnapshotLedgerEntry {
                relation: e.relation.clone(),
                tuple: e.tuple.iter().map(crate::convert::value_to_proto).collect(),
                ..Default::default()
            })
            .collect()
    }
    pb::SnapshotLedger {
        replicated: entries(&l.replicated),
        retracted: entries(&l.retracted),
        ..Default::default()
    }
}

fn ledger_from_proto(l: &pb::SnapshotLedger) -> Result<SnapshotLedger> {
    fn entries(entries: &[pb::SnapshotLedgerEntry]) -> Result<Vec<SnapshotLedgerEntry>> {
        entries
            .iter()
            .map(|e| {
                Ok(SnapshotLedgerEntry {
                    relation: e.relation.to_string(),
                    tuple: e
                        .tuple
                        .iter()
                        .map(crate::convert::value_from_proto)
                        .collect::<Result<_>>()?,
                })
            })
            .collect()
    }
    Ok(SnapshotLedger {
        replicated: entries(&l.replicated)?,
        retracted: entries(&l.retracted)?,
    })
}

impl Command {
    /// The evaluation time carried by this command (nanos since Unix
    /// epoch). Only the variants that trigger an IDB recompute
    /// (`Mutate`, `LoadProgram`) carry one; `0` = unset.
    pub fn eval_time(&self) -> i64 {
        match self {
            Command::Mutate(m) => m.eval_time,
            Command::LoadProgram(l) => l.eval_time,
            Command::DeleteProgram(_) | Command::Noop => 0,
        }
    }

    /// Stamp the evaluation time onto the command (builder-style).
    /// Called by the leader at propose time (and by the local write
    /// path outside replicated mode) so that every node — and every
    /// replay — evaluates `fn:time:now` at the same instant. Variants
    /// that never trigger a recompute are passed through unchanged.
    pub fn with_eval_time(self, nanos: i64) -> Self {
        match self {
            Command::Mutate(mut m) => {
                m.eval_time = nanos;
                Command::Mutate(m)
            }
            Command::LoadProgram(mut l) => {
                l.eval_time = nanos;
                Command::LoadProgram(l)
            }
            other => other,
        }
    }

    /// Serialize to the protobuf wire form.
    pub fn to_proto(&self) -> pb::Command {
        let (type_, payload) = match self {
            Command::Mutate(m) => (
                pb::command::Type::CommandTypeMutate,
                Some(Payload::Mutate(Box::new(m.to_proto()))),
            ),
            Command::LoadProgram(l) => (
                pb::command::Type::CommandTypeLoadProgram,
                Some(Payload::LoadProgram(Box::new(l.to_proto()))),
            ),
            Command::DeleteProgram(d) => (
                pb::command::Type::CommandTypeDeleteProgram,
                Some(Payload::DeleteProgram(Box::new(d.to_proto()))),
            ),
            Command::Noop => (
                pb::command::Type::CommandTypeNoop,
                Some(Payload::Noop(Box::default())),
            ),
        };
        pb::Command {
            r#type: type_.into(),
            payload,
            ..Default::default()
        }
    }

    /// Deserialize from the protobuf wire form.
    pub fn from_proto(cmd: &pb::Command) -> Result<Self> {
        let payload = cmd.payload.as_ref().ok_or_else(|| {
            anyhow!("command payload is required (mutate, load_program, delete_program or noop)")
        })?;
        Ok(match payload {
            Payload::Mutate(m) => Command::Mutate(MutateCommand::from_proto(m)?),
            Payload::LoadProgram(l) => Command::LoadProgram(LoadProgramCommand::from_proto(l)),
            Payload::DeleteProgram(d) => {
                Command::DeleteProgram(DeleteProgramCommand::from_proto(d))
            }
            Payload::Noop(_) => Command::Noop,
        })
    }
}

impl MutateCommand {
    pub fn to_proto(&self) -> pb::MutateCommand {
        pb::MutateCommand {
            program: self.program.clone(),
            ops: self.ops.iter().map(MutationOp::to_proto).collect(),
            eval_time: self.eval_time,
            ..Default::default()
        }
    }

    pub fn from_proto(cmd: &pb::MutateCommand) -> Result<Self> {
        Ok(Self {
            program: cmd.program.to_string(),
            ops: cmd
                .ops
                .iter()
                .map(MutationOp::from_proto)
                .collect::<Result<_>>()?,
            eval_time: cmd.eval_time,
        })
    }
}

impl MutationOp {
    pub fn to_proto(&self) -> pb::MutationOp {
        pb::MutationOp {
            op: match self.kind {
                MutationOpKind::Insert => pb::MutationOpKind::MutationOpInsert,
                MutationOpKind::Retract => pb::MutationOpKind::MutationOpRetract,
            }
            .into(),
            relation: self.relation.clone(),
            tuple: self.tuple.iter().map(crate::convert::value_to_proto).collect(),
            ..Default::default()
        }
    }

    pub fn from_proto(op: &pb::MutationOp) -> Result<Self> {
        let kind = match op.op.as_known() {
            Some(pb::MutationOpKind::MutationOpInsert) => MutationOpKind::Insert,
            Some(pb::MutationOpKind::MutationOpRetract) => MutationOpKind::Retract,
            _ => {
                return Err(anyhow!(
                    "unknown mutation op kind: {}",
                    op.op.to_i32()
                ))
            }
        };
        Ok(Self {
            kind,
            relation: op.relation.to_string(),
            tuple: op
                .tuple
                .iter()
                .map(crate::convert::value_from_proto)
                .collect::<Result<_>>()?,
        })
    }
}

impl LoadProgramCommand {
    pub fn to_proto(&self) -> pb::LoadProgramCommand {
        pb::LoadProgramCommand {
            name: self.name.clone(),
            source: self.source.clone(),
            eval_time: self.eval_time,
            ..Default::default()
        }
    }

    pub fn from_proto(cmd: &pb::LoadProgramCommand) -> Self {
        Self {
            name: cmd.name.to_string(),
            source: cmd.source.to_string(),
            eval_time: cmd.eval_time,
        }
    }
}

impl DeleteProgramCommand {
    pub fn to_proto(&self) -> pb::DeleteProgramCommand {
        pb::DeleteProgramCommand {
            name: self.name.clone(),
            ..Default::default()
        }
    }

    pub fn from_proto(cmd: &pb::DeleteProgramCommand) -> Self {
        Self {
            name: cmd.name.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_command() -> Command {
        Command::Mutate(MutateCommand {
            program: "runtime".into(),
            ops: vec![
                MutationOp {
                    kind: MutationOpKind::Insert,
                    relation: "container".into(),
                    tuple: vec![
                        MValue::String("web".into()),
                        MValue::Number(42),
                        MValue::Float(1.5),
                    ],
                },
                MutationOp {
                    kind: MutationOpKind::Retract,
                    relation: "container".into(),
                    tuple: vec![MValue::String("db".into()), MValue::Number(7), MValue::Float(0.0)],
                },
            ],
            eval_time: 1_700_000_000_000_000_000,
        })
    }

    #[test]
    fn command_roundtrip_mutate() {
        let cmd = sample_command();
        let proto = cmd.to_proto();
        let back = Command::from_proto(&proto).unwrap();
        assert_eq!(cmd, back);
    }

    #[test]
    fn command_roundtrip_load_delete_noop() {
        for cmd in [
            Command::LoadProgram(LoadProgramCommand {
                name: "p".into(),
                source: "q(X) :- p(X).".into(),
                eval_time: 1_700_000_000_000_000_000,
            }),
            Command::DeleteProgram(DeleteProgramCommand { name: "p".into() }),
            Command::Noop,
        ] {
            let back = Command::from_proto(&cmd.to_proto()).unwrap();
            assert_eq!(cmd, back);
        }
    }

    #[test]
    fn with_eval_time_stamps_recompute_variants() {
        let t = 1_234_567_890_000_000_000;
        let mutate = Command::Mutate(MutateCommand {
            program: "p".into(),
            ops: vec![],
            eval_time: 0,
        })
        .with_eval_time(t);
        assert_eq!(mutate.eval_time(), t);

        let load = Command::LoadProgram(LoadProgramCommand {
            name: "p".into(),
            source: "q(X) :- p(X).".into(),
            eval_time: 0,
        })
        .with_eval_time(t);
        assert_eq!(load.eval_time(), t);

        // Variants that never trigger a recompute pass through.
        let noop = Command::Noop.with_eval_time(t);
        assert_eq!(noop.eval_time(), 0);
        let delete = Command::DeleteProgram(DeleteProgramCommand { name: "p".into() })
            .with_eval_time(t);
        assert_eq!(delete.eval_time(), 0);
    }

    #[test]
    fn from_proto_rejects_missing_payload() {
        let proto = pb::Command::default();
        assert!(Command::from_proto(&proto).is_err());
    }

    #[test]
    fn from_proto_rejects_unknown_op_kind() {
        let proto = pb::MutationOp {
            op: buffa::EnumValue::Unknown(99),
            relation: "p".into(),
            ..Default::default()
        };
        assert!(MutationOp::from_proto(&proto).is_err());
    }

    #[test]
    fn snapshot_roundtrip() {
        let snap = Snapshot {
            programs: vec![SnapshotProgram {
                name: "graph".into(),
                source: "path(X,Y) :- edge(X,Y).".into(),
                ledger: SnapshotLedger {
                    replicated: vec![SnapshotLedgerEntry {
                        relation: "edge".into(),
                        tuple: vec![MValue::Number(1), MValue::String("a".into())],
                    }],
                    retracted: vec![SnapshotLedgerEntry {
                        relation: "edge".into(),
                        tuple: vec![MValue::Number(2), MValue::Name("/n".into())],
                    }],
                },
            }],
            last_eval_time: 1_700_000_000_000_000_000,
        };
        let back = Snapshot::from_proto(&snap.to_proto()).unwrap();
        assert_eq!(snap, back);
    }

    #[test]
    fn snapshot_program_without_ledger_decodes_empty() {
        let proto = pb::SnapshotProgram {
            name: "p".into(),
            source: "".into(),
            ledger: ::buffa::MessageField::none(),
            ..Default::default()
        };
        let snap =
            Snapshot::from_proto(&pb::Snapshot { programs: vec![proto], ..Default::default() })
                .unwrap();
        assert_eq!(snap.programs[0].ledger, SnapshotLedger::default());
    }
}
