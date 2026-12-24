//! The scripts of a transaction and what they run with, from the options in [`script_options`].
//!
//! A redeemer says by its purpose and an index what its script stands behind. The index counts in
//! the order of the body, which is not that of the command line.
//!
//! [`script_options`]: super::script_options

use super::script_file::Script;
use super::script_options::{Datum, Run, ScriptArgs, Scripted};
use super::transaction::{parse_execution_units, parse_tx_input, PlutusVersion, ScriptWitness};
use anyhow::{bail, ensure, Context, Result};
use dugite_primitives::hash::{Hash28, Hash32};
use std::collections::BTreeMap;
use std::path::Path;

/// What a script stands behind. The numbers are those of cardano-ledger's `ConwayPlutusPurpose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Purpose {
    Spend = 0,
    Mint = 1,
    Certificate = 2,
    Withdrawal = 3,
    Vote = 4,
    Proposal = 5,
}

/// All that the options with scripts add to a transaction.
#[derive(Debug, Default)]
pub(super) struct ScriptWitnesses {
    pub plutus: Vec<ScriptWitness>,
    /// The CBOR of native scripts
    pub native: Vec<Vec<u8>>,
    /// The outputs that have the other scripts
    pub reference_inputs: Vec<(Hash32, u32)>,
}

/// A script with what it runs with, but not yet what it stands behind.
enum Loaded {
    Native(Vec<u8>),
    Plutus {
        version: PlutusVersion,
        /// None for a script in an output
        script: Option<Vec<u8>>,
        run: Run,
    },
    /// A native script in an output: nothing goes into the witness set.
    Nothing,
}

fn load(args: &ScriptArgs) -> Result<Loaded> {
    match args {
        ScriptArgs::SimpleReference { .. } => Ok(Loaded::Nothing),
        ScriptArgs::PlutusReference { version, run, .. } => Ok(Loaded::Plutus {
            version: *version,
            script: None,
            run: run.clone(),
        }),
        ScriptArgs::File(path, run) => load_file(path, run.as_ref()),
    }
}

fn load_file(path: &Path, run: Option<&Run>) -> Result<Loaded> {
    match (Script::read_checked(path)?, run) {
        (Script::Native(cbor), None) => Ok(Loaded::Native(cbor)),
        (Script::Plutus(version, script), Some(run)) => Ok(Loaded::Plutus {
            version,
            script: Some(script),
            run: run.clone(),
        }),
        (Script::Native(_), Some(_)) => bail!(
            "'{}' has a native script, which takes no redeemer, no datum and no execution units",
            path.display()
        ),
        (Script::Plutus(..), None) => bail!(
            "'{}' has a Plutus script, which needs its redeemer and execution units",
            path.display()
        ),
    }
}

impl ScriptWitnesses {
    pub(super) fn is_empty(&self) -> bool {
        self.plutus.is_empty() && self.native.is_empty() && self.reference_inputs.is_empty()
    }

    fn add_reference(&mut self, args: &ScriptArgs) -> Result<()> {
        if let ScriptArgs::PlutusReference { tx_in, .. }
        | ScriptArgs::SimpleReference { tx_in, .. } = args
        {
            self.reference_inputs.push(parse_tx_input(tx_in)?);
        }
        Ok(())
    }

    fn add(&mut self, script: Loaded, purpose: Purpose, index: usize) -> Result<()> {
        match script {
            Loaded::Nothing => {}
            Loaded::Native(cbor) => self.native.push(cbor),
            Loaded::Plutus {
                version,
                script,
                run,
            } => self.plutus.push(ScriptWitness {
                version,
                script_bytes: script,
                datum_cbor: match &run.datum {
                    Datum::Given(data) => Some(data.read()?),
                    Datum::Inline | Datum::NotGiven => None,
                },
                redeemer_data_cbor: run.redeemer.read()?,
                ex_units: parse_execution_units(&run.units)?,
                purpose,
                redeemer_index: u32::try_from(index)?,
            }),
        }
        Ok(())
    }

    /// `inputs` are the parsed `tx_ins`, `sorted` the inputs of the body.
    pub(super) fn add_inputs(
        &mut self,
        tx_ins: &[Scripted],
        inputs: &[(Hash32, u32)],
        sorted: &[(Hash32, u32)],
    ) -> Result<()> {
        let mut with_script = std::collections::BTreeSet::new();
        for (tx_in, spent) in tx_ins.iter().zip(inputs) {
            let Some(args) = tx_in.scripts.first() else {
                continue;
            };
            let index = sorted
                .binary_search(spent)
                .map_err(|_| anyhow::anyhow!("the input {} is not in the body", tx_in.text))?;
            ensure!(
                with_script.insert(index),
                "input {} is given twice with a script",
                tx_in.text
            );
            self.add_reference(args)?;
            let script = load(args)?;
            if let Loaded::Plutus { version, run, .. } = &script {
                // CIP-69: a PlutusV3 script can do without a datum.
                ensure!(
                    run.datum != Datum::NotGiven || *version == PlutusVersion::V3,
                    "the input {} needs its datum, --tx-in-datum-file for example, or \
                     --tx-in-inline-datum-present if the datum is in the output: only a PlutusV3 \
                     script can do without",
                    tx_in.text
                );
            }
            self.add(script, Purpose::Spend, index)?;
        }
        Ok(())
    }

    /// Certificates or proposals. `sorted` has them as in the body, each once.
    ///
    /// Of one that is given twice cardano-cli 11.7 takes the last script, and no script if the last
    /// has none; the outputs with the scripts before it stay reference inputs.
    pub(super) fn add_items(
        &mut self,
        purpose: Purpose,
        given: &[Scripted],
        items: &[Vec<u8>],
        sorted: &[Vec<u8>],
    ) -> Result<()> {
        let mut last = BTreeMap::new();
        for (one, item) in given.iter().zip(items) {
            let script = match one.scripts.first() {
                Some(args) => {
                    self.add_reference(args)?;
                    load(args)?
                }
                None => Loaded::Nothing,
            };
            let index = sorted
                .iter()
                .position(|other| other == item)
                .with_context(|| format!("'{}' is not in the body", one.text))?;
            // A registration without a deposit needs no witness: cardano-cli leaves the script out.
            if purpose != Purpose::Certificate || !item.starts_with(&[0x82, 0x00]) {
                last.insert(index, script);
            }
        }
        for (index, script) in last {
            self.add(script, purpose, index)?;
        }
        Ok(())
    }

    /// `accounts` are those of `withdrawals`, `sorted` has them as in the body, each once.
    pub(super) fn add_withdrawals(
        &mut self,
        withdrawals: &[Scripted],
        accounts: &[Vec<u8>],
        sorted: &[Vec<u8>],
    ) -> Result<()> {
        for (withdrawal, account) in withdrawals.iter().zip(accounts) {
            let Some(args) = withdrawal.scripts.first() else {
                continue;
            };
            self.add_reference(args)?;
            let script = load(args)?;
            // cardano-cli counts a redeemer for each time, and the body has the account once.
            ensure!(
                !matches!(script, Loaded::Plutus { .. })
                    || accounts.iter().filter(|other| *other == account).count() == 1,
                "the account of --withdrawal {} is given twice, and has a Plutus script",
                withdrawal.text
            );
            let index = sorted
                .iter()
                .position(|other| other == account)
                .with_context(|| format!("'{}' is not in the body", withdrawal.text))?;
            self.add(script, Purpose::Withdrawal, index)?;
        }
        Ok(())
    }

    /// `voters` has for each file the place of its first voter among all voters of the body.
    ///
    /// As in cardano-cli 11.7 the script of a file is that of its first voter, and of several files
    /// with the same first voter the first one decides, also if it has no script.
    pub(super) fn add_votes(&mut self, files: &[Scripted], voters: &[usize]) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for (file, voter) in files.iter().zip(voters) {
            let first = seen.insert(*voter);
            let Some(args) = file.scripts.first() else {
                continue;
            };
            self.add_reference(args)?;
            let script = load(args)?;
            if first {
                self.add(script, Purpose::Vote, *voter)?;
            }
        }
        Ok(())
    }

    /// `policies` are those of the body, ascending. Each needs its script, as in cardano-cli:
    /// neither `sign` nor `assemble` adds one, and no node takes the transaction without it.
    pub(super) fn add_mints(&mut self, mints: &[Scripted], policies: &[Vec<u8>]) -> Result<()> {
        if mints.is_empty() {
            return Ok(());
        }
        ensure!(
            mints.len() == 1,
            "give --mint once: --mint \"5 policy_id.asset_name + 3 policy_id.asset_name\""
        );
        let mut last = BTreeMap::new();
        for args in mints.iter().flat_map(|mint| &mint.scripts) {
            self.add_reference(args)?;
            let policy = match args {
                ScriptArgs::File(path, _) => Script::read(path)?.hash(),
                ScriptArgs::PlutusReference { policy, .. }
                | ScriptArgs::SimpleReference { policy, .. } => {
                    let policy = policy.as_deref().unwrap_or_default();
                    Hash28::from_hex(policy).with_context(|| format!("--policy-id '{policy}'"))?
                }
            };
            let index = policies
                .iter()
                .position(|other| other.as_slice() == policy.as_bytes())
                .with_context(|| {
                    format!("--mint has no asset of the policy {policy}, which has a script")
                })?;
            last.insert(index, load(args)?);
        }
        if let Some(index) = (0..policies.len()).find(|index| !last.contains_key(index)) {
            bail!(
                "--mint has assets of the policy {}, but not its script",
                hex::encode(&policies[index])
            );
        }
        for (index, script) in last {
            self.add(script, Purpose::Mint, index)?;
        }
        Ok(())
    }
}
