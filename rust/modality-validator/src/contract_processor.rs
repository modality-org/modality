use crate::invoke_engine::WasmInvokeEngine;
use crate::predicate_executor::PredicateExecutor;
use crate::program_executor::ProgramExecutor;
use anyhow::Result;
use modality_common::contract_store::{CommitFile, Emitter};
use modality_common::independent_replay::{
    accepted_state_oracle_keys_from_commits, commit_has_invoke, expand_prefix,
    frozen_invoke_context, predicate_input_with_commit_replay_bundle, wasm_modules_from_commits,
    ReplayWasm,
};
use modality_datastore::models::{
    AssetBalance, Commit, ContractAsset, ReceivedSend, SendRecord, WasmModule,
};
use modality_datastore::DatastoreManager;
use modality_wasm_runtime::{WasmExecutor, DEFAULT_GAS_LIMIT};
use modality_wasm_validation::PredicateContext;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Represents a state change from processing a commit action
#[derive(Debug, Clone)]
pub enum StateChange {
    AssetCreated {
        contract_id: String,
        asset_id: String,
        quantity: u64,
        divisibility: u64,
    },
    AssetSent {
        contract_id: String,
        asset_id: String,
        to_contract: String,
        amount: u64,
        commit_id: String,
    },
    AssetReceived {
        from_contract: String,
        from_asset_id: String,
        to_contract: String,
        amount: u64,
        send_commit_id: String,
    },
    Posted {
        contract_id: String,
        path: String,
        value: String,
    },
    WasmUploaded {
        contract_id: String,
        module_name: String,
        sha256_hash: String,
        gas_limit: u64,
    },
    WasmExecuted {
        contract_id: String,
        module_name: String,
        gas_used: u64,
    },
    ProgramInvoked {
        contract_id: String,
        program_name: String,
        gas_used: u64,
        actions_count: usize,
    },
}

/// The writes of one commit. Actions read through it, and nothing reaches
/// the datastore until every action of the commit has passed, so a commit
/// that fails part-way (or waits for a prefix cert and is retried) leaves no
/// debit, post or asset behind.
#[derive(Default)]
struct StagedWrites {
    assets: HashMap<(String, String), ContractAsset>,
    balances: HashMap<(String, String, String), AssetBalance>,
    received: HashMap<String, ReceivedSend>,
    sends: Vec<SendRecord>,
    data: Vec<(String, Vec<u8>)>,
    wasm: Vec<WasmModule>,
}

impl StagedWrites {
    async fn asset(
        &self,
        ds: &DatastoreManager,
        contract_id: &str,
        asset_id: &str,
    ) -> Result<Option<ContractAsset>> {
        if let Some(asset) = self
            .assets
            .get(&(contract_id.to_string(), asset_id.to_string()))
        {
            return Ok(Some(asset.clone()));
        }
        let keys = [
            ("contract_id".to_string(), contract_id.to_string()),
            ("asset_id".to_string(), asset_id.to_string()),
        ]
        .into_iter()
        .collect();
        ContractAsset::find_one_multi(ds, keys).await
    }

    fn put_asset(&mut self, asset: ContractAsset) {
        self.assets
            .insert((asset.contract_id.clone(), asset.asset_id.clone()), asset);
    }

    async fn balance(
        &self,
        ds: &DatastoreManager,
        contract_id: &str,
        asset_id: &str,
        owner_contract_id: &str,
    ) -> Result<Option<AssetBalance>> {
        let key = (
            contract_id.to_string(),
            asset_id.to_string(),
            owner_contract_id.to_string(),
        );
        if let Some(balance) = self.balances.get(&key) {
            return Ok(Some(balance.clone()));
        }
        let keys = [
            ("contract_id".to_string(), key.0),
            ("asset_id".to_string(), key.1),
            ("owner_contract_id".to_string(), key.2),
        ]
        .into_iter()
        .collect();
        AssetBalance::find_one_multi(ds, keys).await
    }

    fn put_balance(&mut self, balance: AssetBalance) {
        self.balances.insert(
            (
                balance.contract_id.clone(),
                balance.asset_id.clone(),
                balance.owner_contract_id.clone(),
            ),
            balance,
        );
    }

    async fn received(&self, ds: &DatastoreManager, key: &str) -> Result<Option<ReceivedSend>> {
        if let Some(received) = self.received.get(key) {
            return Ok(Some(received.clone()));
        }
        let keys = [("send_commit_id".to_string(), key.to_string())]
            .into_iter()
            .collect();
        ReceivedSend::find_one_multi(ds, keys).await
    }

    async fn flush(self, ds: &DatastoreManager) -> Result<()> {
        for asset in self.assets.values() {
            asset.save_to_final(ds).await?;
        }
        for balance in self.balances.values() {
            balance.save_to_final(ds).await?;
        }
        for received in self.received.values() {
            received.save_to_final(ds).await?;
        }
        for send in &self.sends {
            send.save_to_final(ds).await?;
        }
        for module in &self.wasm {
            module.save_to_final(ds).await?;
        }
        for (key, value) in &self.data {
            ds.set_data_by_key(key, value).await?;
        }
        Ok(())
    }
}

/// Where an applied commit's expanded body is kept: the actions its
/// `invoke`s emitted, and the program that emitted each. A later commit reads
/// its history from here instead of running every earlier invoke again.
fn expanded_key(contract_id: &str, commit_id: &str) -> String {
    format!("/expanded_commits/{contract_id}/{commit_id}")
}

/// Where the gas a sequenced commit used is kept.
pub fn gas_key(contract_id: &str, commit_id: &str) -> String {
    format!("/commit_gas/{contract_id}/{commit_id}")
}

/// The gas a sequenced commit used, as recorded when it was applied.
pub async fn recorded_gas(
    ds: &DatastoreManager,
    contract_id: &str,
    commit_id: &str,
) -> Result<Option<modality_common::gas::GasUsed>> {
    Ok(ds
        .get_data_by_key(&gas_key(contract_id, commit_id))
        .await?
        .and_then(|bytes| serde_json::from_slice(&bytes).ok()))
}

fn encode_expanded(commit: &CommitFile) -> Result<Vec<u8>> {
    let emitters: Vec<Value> = commit
        .body
        .iter()
        .map(|action| match &action.emitted_by {
            Some(e) => serde_json::json!({"program": e.program, "sha256": e.sha256}),
            None => Value::Null,
        })
        .collect();
    Ok(serde_json::to_vec(
        &serde_json::json!({"commit": commit, "emitted_by": emitters}),
    )?)
}

fn decode_expanded(bytes: &[u8]) -> Option<CommitFile> {
    let stored: Value = serde_json::from_slice(bytes).ok()?;
    let mut commit: CommitFile = serde_json::from_value(stored.get("commit")?.clone()).ok()?;
    let emitters = stored.get("emitted_by")?.as_array()?;
    if emitters.len() != commit.body.len() {
        return None;
    }
    for (action, emitter) in commit.body.iter_mut().zip(emitters) {
        action.emitted_by = match emitter {
            Value::Null => None,
            e => Some(Emitter {
                program: e.get("program")?.as_str()?.to_string(),
                sha256: e.get("sha256")?.as_str()?.to_string(),
            }),
        };
    }
    Some(commit)
}

fn describe_send(send_commit_id: &str, index: u64) -> String {
    if index == 0 {
        format!("SEND commit {send_commit_id}")
    } else {
        format!("SEND {index} of commit {send_commit_id}")
    }
}

/// Processes contract commits and manages asset state during consensus
pub struct ContractProcessor {
    datastore: Arc<Mutex<DatastoreManager>>,
    predicate_executor: PredicateExecutor,
    #[allow(dead_code)]
    program_executor: ProgramExecutor,
    /// The gas the last `process_commit` used, once it was metered: also
    /// when the commit was refused after that, so its work can be charged.
    last_gas: std::sync::Mutex<Option<modality_common::gas::GasUsed>>,
    /// Certificate fees the last `process_commit` owes: the quote for each
    /// prefix its RECVs and REPOSTs consumed, split among the named
    /// validators.
    cert_fees: std::sync::Mutex<Vec<(String, u64)>>,
}

/// A dest `RECV` or `REPOST` whose source prefix has no validator quorum yet.
/// The commit waits; the validators that apply it are asked to certify.
#[derive(Debug)]
pub struct MissingPrefixCert {
    pub action: String,
    pub source_contract: String,
    pub through_commit: String,
    pub have: usize,
    pub need: usize,
}

impl std::fmt::Display for MissingPrefixCert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} rejected: missing prefix_cert QC for source commit '{}' on '{}' (have {}, need {})",
            self.action, self.through_commit, self.source_contract, self.have, self.need
        )
    }
}

impl std::error::Error for MissingPrefixCert {}

impl ContractProcessor {
    pub fn new(datastore: Arc<Mutex<DatastoreManager>>) -> Self {
        let predicate_executor = PredicateExecutor::new(Arc::clone(&datastore), DEFAULT_GAS_LIMIT);
        let program_executor = ProgramExecutor::new(Arc::clone(&datastore), DEFAULT_GAS_LIMIT);
        Self {
            datastore,
            predicate_executor,
            program_executor,
            last_gas: std::sync::Mutex::new(None),
            cert_fees: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Certificate fees the last `process_commit` owes, by validator.
    pub fn cert_fees(&self) -> Vec<(String, u64)> {
        self.cert_fees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Owe the certificate fee for consuming the prefix of `source` through
    /// `through`: the network's `validation_fees` quote of its gas, split
    /// equally among the named validators. Which validators' certificates a
    /// node holds when it applies can differ between nodes, so the split is
    /// over the named set, which every node agrees on.
    async fn owe_cert_fee(&self, ds: &DatastoreManager, source: &str, through: &str) -> Result<()> {
        if !ds.dest_apply_requires_validator_cert().unwrap_or(false) {
            return Ok(());
        }
        let (_, _, gas) = crate::prefix_cert::build_prefix_from_store(ds, source, through).await?;
        let fee = ds.validation_fees()?.quote(gas);
        let split = modality_common::gas::split_equally(fee, &ds.validators()?);
        self.cert_fees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(split);
        Ok(())
    }

    /// The gas the last `process_commit` used, if it got as far as metering.
    pub fn last_gas(&self) -> Option<modality_common::gas::GasUsed> {
        *self.last_gas.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_last_gas(&self, gas: Option<modality_common::gas::GasUsed>) {
        *self.last_gas.lock().unwrap_or_else(|e| e.into_inner()) = gas;
    }

    pub async fn assert_source_commit_sequenced(
        ds: &DatastoreManager,
        source_contract: &str,
        source_commit: &str,
        action: &str,
    ) -> Result<Commit> {
        let keys = [
            ("contract_id".to_string(), source_contract.to_string()),
            ("commit_id".to_string(), source_commit.to_string()),
        ]
        .into_iter()
        .collect();
        let commit = Commit::find_one_multi(ds, keys).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{} rejected: source commit '{}' was not found on contract '{}'",
                action,
                source_commit,
                source_contract
            )
        })?;
        if commit.is_sequenced() {
            Ok(commit)
        } else {
            anyhow::bail!(
                "{} rejected: source commit '{}' on '{}' has not been sequenced",
                action,
                source_commit,
                source_contract
            )
        }
    }

    /// REPOST may only snapshot a source commit that consensus has already sequenced.
    pub async fn assert_repost_source_sequenced(
        ds: &DatastoreManager,
        spec: &modality_common::contract_store::RepostAction,
    ) -> Result<()> {
        Self::assert_source_commit_sequenced(
            ds,
            &spec.source_contract,
            &spec.source_commit,
            "REPOST",
        )
        .await?;
        Ok(())
    }

    /// Dest apply that requires certs consumes a QC on the source prefix through C.
    pub async fn assert_source_prefix_qc(
        ds: &DatastoreManager,
        source_contract: &str,
        through_commit: &str,
        source_path: Option<&str>,
        value: Option<&Value>,
        action: &str,
    ) -> Result<()> {
        if !ds.dest_apply_requires_validator_cert().unwrap_or(false) {
            return Ok(());
        }
        let named = ds.validators()?;
        let n = named.len();
        let threshold = crate::prefix_cert::qc_threshold(
            n,
            ds.validator_qc_numerator()
                .unwrap_or(modality_datastore::VALIDATOR_QC_NUMERATOR),
            ds.validator_qc_denominator()
                .unwrap_or(modality_datastore::VALIDATOR_QC_DENOMINATOR),
        );
        let (_, digest, _) =
            crate::prefix_cert::build_prefix_from_store(ds, source_contract, through_commit)
                .await?;
        let certs = ds.list_prefix_certs(source_contract, through_commit)?;
        let have = crate::prefix_cert::matching_qc_signers(
            &certs,
            &named,
            &digest,
            source_contract,
            through_commit,
            source_path,
            value,
        );
        if n == 0 || have < threshold {
            return Err(MissingPrefixCert {
                action: action.to_string(),
                source_contract: source_contract.to_string(),
                through_commit: through_commit.to_string(),
                have,
                need: if n == 0 { 1 } else { threshold },
            }
            .into());
        }
        Ok(())
    }

    /// Process a commit during consensus ordering
    ///
    /// This method:
    /// 1. Rejects the commit if local first-contract model governance would
    /// 2. Saves the commit to the datastore for future reference
    /// 3. Processes all actions in the commit
    /// 4. Returns state changes that occurred
    pub async fn process_commit(
        &self,
        contract_id: &str,
        commit_id: &str,
        commit_data: &str,
    ) -> Result<Vec<StateChange>> {
        self.set_last_gas(None);
        self.cert_fees
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let validation_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let pending = crate::sequenced_rules::parse_commit_file(commit_data)?;
        let (expanded, gas) = self
            .assert_same_rules_as_local_verify(
                contract_id,
                commit_id,
                &pending,
                validation_timestamp,
            )
            .await?;

        // Save the original posted commit so a stranger can replay invoke + rules.
        {
            let ds = self.datastore.lock().await;

            let commit = Commit {
                contract_id: contract_id.to_string(),
                commit_id: commit_id.to_string(),
                commit_data: commit_data.to_string(),
                timestamp: validation_timestamp,
                in_batch: None,
            };
            commit.save_to_final(&ds).await?;
        }

        let mut state_changes = Vec::new();
        let mut staged = StagedWrites::default();
        let mut send_index = 0u64;
        staged
            .data
            .push((gas_key(contract_id, commit_id), serde_json::to_vec(&gas)?));

        for action in &expanded.body {
            let method = action.method.as_str();
            let action_value = serde_json::to_value(action)?;

            match method {
                "create" => {
                    state_changes.push(
                        self.process_create(contract_id, commit_id, &action.value, &mut staged)
                            .await?,
                    );
                }
                "send" => {
                    state_changes.push(
                        self.process_send(
                            contract_id,
                            commit_id,
                            send_index,
                            &action.value,
                            &mut staged,
                        )
                        .await?,
                    );
                    send_index += 1;
                }
                "recv" => {
                    state_changes.push(
                        self.process_recv(contract_id, commit_id, &action.value, &mut staged)
                            .await?,
                    );
                }
                "post" => {
                    state_changes.push(
                        self.process_post(contract_id, &action_value, &mut staged)
                            .await?,
                    );
                }
                "repost" => {
                    state_changes.push(
                        self.process_repost(contract_id, &action_value, &mut staged)
                            .await?,
                    );
                }
                _ => {}
            }
        }

        if commit_has_invoke(&pending) {
            staged.data.push((
                expanded_key(contract_id, commit_id),
                encode_expanded(&expanded)?,
            ));
        }

        {
            let ds = self.datastore.lock().await;
            staged.flush(&ds).await?;
        }

        if commit_has_invoke(&pending) {
            let program_name = pending
                .body
                .iter()
                .filter(|action| action.method.eq_ignore_ascii_case("invoke"))
                .filter_map(|action| action.path.as_deref())
                .next_back()
                .unwrap_or("program")
                .trim_end_matches(".wasm")
                .split('/')
                .next_back()
                .unwrap_or("program");
            state_changes.push(StateChange::ProgramInvoked {
                contract_id: contract_id.to_string(),
                program_name: program_name.to_string(),
                gas_used: gas.fuel,
                actions_count: expanded
                    .body
                    .iter()
                    .filter(|action| {
                        !pending.body.iter().any(|original| {
                            original.method == action.method
                                && original.path == action.path
                                && original.value == action.value
                        })
                    })
                    .count(),
            });
        }

        Ok(state_changes)
    }

    async fn assert_same_rules_as_local_verify(
        &self,
        contract_id: &str,
        commit_id: &str,
        pending: &CommitFile,
        validation_timestamp: u64,
    ) -> Result<(CommitFile, modality_common::gas::GasUsed)> {
        use modality_common::gas;
        let (accepted_raw, theory, schedule, metered_only) = {
            let ds = self.datastore.lock().await;
            crate::sequenced_rules::assert_extends_head(
                &ds,
                contract_id,
                commit_id,
                pending.head.parent.as_deref(),
            )
            .await?;
            let chain = crate::sequenced_rules::load_sequenced_parent_chain(
                &ds,
                contract_id,
                pending.head.parent.as_deref(),
            )
            .await?;
            let schedule = ds.gas_schedule()?;
            // The network writes the MOD contract (genesis, mints); nobody
            // pays for those, so they are metered but not limited.
            let network_written = ds.mod_contract_id()?.is_some_and(|id| {
                modality_common::peer_id::key_form(&id)
                    == modality_common::peer_id::key_form(contract_id)
            });
            (
                chain,
                crate::sequenced_rules::network_theory(&ds)?,
                schedule.unwrap_or(&gas::SCHEDULE_V1),
                schedule.is_none() || network_written,
            )
        };
        if theory.at(accepted_raw.len()) != modality_lang::TheoryVersion::V0 {
            modality_common::commit_signatures::verify_commit_signatures(contract_id, pending)?;
        }
        let accepted_files: Vec<CommitFile> =
            accepted_raw.iter().map(|(_, file)| file.clone()).collect();
        let mut wasm = wasm_modules_from_commits(&accepted_files)?;
        for module in wasm_modules_from_commits(std::slice::from_ref(pending))? {
            if modality_common::independent_replay::lookup_wasm(&wasm, &module.path).is_none() {
                wasm.push(module);
            }
        }
        self.merge_datastore_wasm(contract_id, pending, &mut wasm)
            .await?;

        let mut engine = WasmInvokeEngine::new(DEFAULT_GAS_LIMIT);
        let accepted_expanded = if accepted_raw.iter().any(|(_, file)| commit_has_invoke(file)) {
            match self.stored_expansions(contract_id, &accepted_raw).await? {
                Some(expanded) => expanded,
                None => expand_prefix(contract_id, &accepted_raw, &wasm, Some(&mut engine))?.0,
            }
        } else {
            accepted_raw.iter().map(|(_, file)| file.clone()).collect()
        };
        let governing = gas::governing_source(&accepted_expanded, pending);
        let limit = if metered_only {
            u64::MAX
        } else {
            gas::commit_limit(schedule, pending)
        };
        let before_programs = gas::meter(schedule, &governing, pending, pending, 0);
        self.set_last_gas(Some(before_programs));
        gas::within_limit(&before_programs, limit)?;
        let mut fuel = 0;
        let pending_expanded = if commit_has_invoke(pending) {
            let ctx = frozen_invoke_context(contract_id, commit_id, pending, &accepted_expanded);
            let expansion = modality_common::independent_replay::expand_invoke_actions_within(
                pending,
                &wasm,
                &ctx,
                &mut engine,
                limit.saturating_sub(before_programs.total()),
                &mut fuel,
            );
            match expansion {
                Ok((expanded, _)) => expanded,
                Err(err) => {
                    // The fuel a failed program burned is still work done.
                    self.set_last_gas(Some(gas::meter(
                        schedule, &governing, pending, pending, fuel,
                    )));
                    return Err(err);
                }
            }
        } else {
            pending.clone()
        };
        let used = gas::meter(schedule, &governing, pending, &pending_expanded, fuel);
        self.set_last_gas(Some(used));
        gas::within_limit(&used, limit)?;
        if theory.at(accepted_raw.len()) != modality_lang::TheoryVersion::V0 {
            pending_expanded.validate_at(theory.at(accepted_raw.len()).reads_numeric_types())?;
        }
        crate::sequenced_rules::validate_against_local_rules_for_commit_at(
            &accepted_expanded,
            &pending_expanded,
            commit_id,
            contract_id,
            Some(validation_timestamp),
            theory,
        )?;
        Ok((pending_expanded, used))
    }

    /// The history's expanded bodies as they were stored when each commit
    /// was applied, or `None` when one with an `invoke` has none stored
    /// (applied before expansions were kept); then the caller expands them all.
    async fn stored_expansions(
        &self,
        contract_id: &str,
        accepted: &[(String, CommitFile)],
    ) -> Result<Option<Vec<CommitFile>>> {
        let ds = self.datastore.lock().await;
        let mut expanded = Vec::with_capacity(accepted.len());
        for (id, file) in accepted {
            if !commit_has_invoke(file) {
                expanded.push(file.clone());
                continue;
            }
            match ds
                .get_data_by_key(&expanded_key(contract_id, id))
                .await?
                .and_then(|bytes| decode_expanded(&bytes))
            {
                Some(commit) => expanded.push(commit),
                None => return Ok(None),
            }
        }
        Ok(Some(expanded))
    }

    async fn merge_datastore_wasm(
        &self,
        contract_id: &str,
        pending: &CommitFile,
        wasm: &mut Vec<ReplayWasm>,
    ) -> Result<()> {
        for action in &pending.body {
            if !action.method.eq_ignore_ascii_case("invoke") {
                continue;
            }
            let Some(path) = action.path.as_deref() else {
                continue;
            };
            if modality_common::independent_replay::lookup_wasm(wasm, path).is_some() {
                continue;
            }
            let ds = self.datastore.lock().await;
            if let Some(module) =
                WasmModule::find_by_contract_and_path_multi(&ds, contract_id, path).await?
            {
                if !module.verify_hash() {
                    anyhow::bail!("WASM module hash verification failed for {path}");
                }
                wasm.push(ReplayWasm {
                    path: modality_common::independent_replay::host_path(path),
                    sha256: module.sha256_hash.clone(),
                    gas_limit: module.gas_limit,
                    bytes_b64: base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &module.wasm_bytes,
                    ),
                });
            }
        }
        Ok(())
    }

    async fn process_create(
        &self,
        contract_id: &str,
        commit_id: &str,
        value: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        let asset_id = value
            .get("asset_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("CREATE missing asset_id"))?;

        let quantity = value
            .get("quantity")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("CREATE missing quantity"))?;

        let divisibility = value
            .get("divisibility")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("CREATE missing divisibility"))?;

        // Display only. 10^19 overflows a u64, so at most 19 places.
        let decimals =
            match value.get("decimals") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().filter(|d| *d <= 19).ok_or_else(|| {
                    anyhow::anyhow!("CREATE decimals must be a whole number up to 19")
                })? as u32),
            };

        let ds = self.datastore.lock().await;

        if staged.asset(&ds, contract_id, asset_id).await?.is_some() {
            anyhow::bail!(
                "Asset {} already exists in contract {}",
                asset_id,
                contract_id
            );
        }

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();

        staged.put_asset(ContractAsset {
            contract_id: contract_id.to_string(),
            asset_id: asset_id.to_string(),
            quantity,
            divisibility,
            created_at: timestamp,
            creator_commit_id: commit_id.to_string(),
            decimals,
        });

        // The creating contract holds the whole quantity.
        staged.put_balance(AssetBalance {
            contract_id: contract_id.to_string(),
            asset_id: asset_id.to_string(),
            owner_contract_id: contract_id.to_string(),
            balance: quantity,
        });

        Ok(StateChange::AssetCreated {
            contract_id: contract_id.to_string(),
            asset_id: asset_id.to_string(),
            quantity,
            divisibility,
        })
    }

    /// Process a SEND action during consensus
    ///
    /// Validates:
    /// - Asset exists in the sending contract
    /// - Amount is divisible by asset divisibility
    /// - Sender has sufficient balance (balance >= amount)
    ///
    /// If validation passes:
    /// - Deducts amount from sender's balance
    /// - Records the SEND as the `send_index`-th of its commit, for RECV
    async fn process_send(
        &self,
        contract_id: &str,
        commit_id: &str,
        send_index: u64,
        value: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        let asset_id = value
            .get("asset_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("SEND missing asset_id"))?;

        let to_contract = value
            .get("to_contract")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("SEND missing to_contract"))?;

        let amount = value
            .get("amount")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow::anyhow!("SEND missing amount"))?;

        let asset_contract = match value.get("asset_contract") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| anyhow::anyhow!("SEND asset_contract must be a contract id"))?,
            ),
        };
        if asset_contract == Some(contract_id) {
            anyhow::bail!("SEND of the contract's own asset must omit asset_contract");
        }
        let creator = asset_contract.unwrap_or(contract_id);
        let memo = value.get("memo").filter(|m| !m.is_null()).cloned();

        let ds = self.datastore.lock().await;

        let asset = staged.asset(&ds, creator, asset_id).await?.ok_or_else(|| {
            anyhow::anyhow!("Asset {} not found in contract {}", asset_id, creator)
        })?;

        // Check if amount is valid (respects divisibility)
        if amount % asset.divisibility != 0 && asset.divisibility > 1 {
            anyhow::bail!(
                "Amount {} is not divisible by asset divisibility {}",
                amount,
                asset.divisibility
            );
        }

        let mut balance = staged
            .balance(&ds, creator, asset_id, contract_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "No balance found for asset {} of {} in contract {}",
                    asset_id,
                    creator,
                    contract_id
                )
            })?;

        if balance.balance < amount {
            anyhow::bail!(
                "Insufficient balance: have {}, need {}",
                balance.balance,
                amount
            );
        }

        balance.balance -= amount;
        staged.put_balance(balance);
        staged.sends.push(SendRecord {
            send_commit_id: commit_id.to_string(),
            send_index,
            from_contract: contract_id.to_string(),
            asset_id: asset_id.to_string(),
            to_contract: to_contract.to_string(),
            amount,
            asset_contract: asset_contract.unwrap_or_default().to_string(),
            memo,
        });

        Ok(StateChange::AssetSent {
            contract_id: contract_id.to_string(),
            asset_id: asset_id.to_string(),
            to_contract: to_contract.to_string(),
            amount,
            commit_id: commit_id.to_string(),
        })
    }

    /// Process a RECV action during consensus
    ///
    /// `send_index` (default 0) picks which SEND of the source commit, in
    /// order after `invoke` expansion.
    ///
    /// Validates:
    /// - SEND commit exists, holds that SEND, and is sequenced
    /// - When dest apply requires certs, a prefix QC through that SEND commit
    /// - That SEND has not already been received (prevents double-receive)
    /// - RECV is by the intended recipient (to_contract matches)
    ///
    /// If validation passes:
    /// - Marks the SEND as received (in ReceivedSend table)
    /// - Credits the amount to receiver's balance
    async fn process_recv(
        &self,
        contract_id: &str,
        commit_id: &str,
        value: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        let send_commit_id = value
            .get("send_commit_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("RECV missing send_commit_id"))?;
        let send_index = match value.get("send_index") {
            None | Some(Value::Null) => 0,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("RECV send_index must be a whole number"))?,
        };
        let which = describe_send(send_commit_id, send_index);

        let ds = self.datastore.lock().await;

        let received_key = ReceivedSend::key_for(send_commit_id, send_index);
        if let Some(existing) = staged.received(&ds, &received_key).await? {
            anyhow::bail!(
                "{} already received by contract {} in commit {}",
                which,
                existing.recv_contract_id,
                existing.recv_commit_id
            );
        }

        let send_commit_data = Commit::find_by_id_multi(&ds, send_commit_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "RECV rejected: SEND commit '{}' was not found",
                    send_commit_id
                )
            })?;
        if !send_commit_data.is_sequenced() {
            anyhow::bail!(
                "RECV rejected: SEND commit '{}' on '{}' has not been sequenced",
                send_commit_id,
                send_commit_data.contract_id
            );
        }
        Self::assert_source_prefix_qc(
            &ds,
            &send_commit_data.contract_id,
            send_commit_id,
            None,
            None,
            "RECV",
        )
        .await?;
        self.owe_cert_fee(&ds, &send_commit_data.contract_id, send_commit_id)
            .await?;

        let send = Self::find_send(&ds, &send_commit_data, send_index).await?;

        if modality_common::peer_id::key_form(&send.to_contract)
            != modality_common::peer_id::key_form(contract_id)
        {
            anyhow::bail!(
                "RECV rejected: contract {} is not the intended recipient. SEND was to {}",
                contract_id,
                send.to_contract
            );
        }
        Self::check_recv_claims(value, &send, contract_id, &which)?;

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        staged.received.insert(
            received_key.clone(),
            ReceivedSend {
                send_commit_id: received_key,
                recv_contract_id: contract_id.to_string(),
                recv_commit_id: commit_id.to_string(),
                received_at: timestamp,
            },
        );

        let mut balance = staged
            .balance(&ds, send.creator(), &send.asset_id, contract_id)
            .await?
            .unwrap_or_else(|| AssetBalance {
                contract_id: send.creator().to_string(),
                asset_id: send.asset_id.clone(),
                owner_contract_id: contract_id.to_string(),
                balance: 0,
            });
        balance.balance = balance
            .balance
            .checked_add(send.amount)
            .ok_or_else(|| anyhow::anyhow!("RECV rejected: balance overflow"))?;
        staged.put_balance(balance);

        Ok(StateChange::AssetReceived {
            from_contract: send.from_contract,
            from_asset_id: send.asset_id,
            to_contract: contract_id.to_string(),
            amount: send.amount,
            send_commit_id: send_commit_id.to_string(),
        })
    }

    /// A `RECV` may state what it receives: `from_contract`, `asset_contract`
    /// (omitted for an asset the receiving contract created), `asset_id`,
    /// `amount` and `memo`. Each stated field must match the SEND, so rules
    /// and programs can read what a commit takes in from the commit itself.
    fn check_recv_claims(
        value: &Value,
        send: &SendRecord,
        contract_id: &str,
        which: &str,
    ) -> Result<()> {
        let claim = |name: &str| value.get(name).filter(|v| !v.is_null());
        let mismatch = |name: &str, claimed: &Value, actual: String| {
            anyhow::anyhow!("RECV rejected: {which} has {name} {actual}, not {claimed}")
        };
        if let Some(claimed) = claim("from_contract") {
            if claimed.as_str() != Some(send.from_contract.as_str()) {
                return Err(mismatch(
                    "from_contract",
                    claimed,
                    send.from_contract.clone(),
                ));
            }
        }
        let creator = send.creator();
        if claim("asset_id").is_some() || claim("asset_contract").is_some() {
            let claimed_creator = match claim("asset_contract") {
                Some(c) if c.as_str() == Some(contract_id) => {
                    anyhow::bail!("RECV of the contract's own asset must omit asset_contract")
                }
                Some(c) => c.as_str(),
                None => Some(contract_id),
            };
            if claimed_creator != Some(creator) {
                return Err(match claim("asset_contract") {
                    Some(claimed) => mismatch("asset_contract", claimed, creator.to_string()),
                    None => anyhow::anyhow!(
                        "RECV rejected: {which} moves an asset of {creator}, not one this contract created; name it with asset_contract"
                    ),
                });
            }
        }
        if let Some(claimed) = claim("asset_id") {
            if claimed.as_str() != Some(send.asset_id.as_str()) {
                return Err(mismatch("asset_id", claimed, send.asset_id.clone()));
            }
        }
        if let Some(claimed) = claim("amount") {
            if claimed.as_u64() != Some(send.amount) {
                return Err(mismatch("amount", claimed, send.amount.to_string()));
            }
        }
        if let Some(claimed) = claim("memo") {
            if send.memo.as_ref() != Some(claimed) {
                let actual = send
                    .memo
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| "none".to_string());
                return Err(mismatch("memo", claimed, actual));
            }
        }
        Ok(())
    }

    /// The `index`-th SEND of a sequenced commit: its record, or, for a
    /// commit applied before SENDs were recorded, its hand-written SENDs.
    async fn find_send(ds: &DatastoreManager, commit: &Commit, index: u64) -> Result<SendRecord> {
        let which = describe_send(&commit.commit_id, index);
        if let Some(record) = SendRecord::find(ds, &commit.commit_id, index).await? {
            if record.from_contract != commit.contract_id {
                anyhow::bail!(
                    "RECV rejected: {} is recorded from '{}', not '{}'",
                    which,
                    record.from_contract,
                    commit.contract_id
                );
            }
            return Ok(record);
        }
        let parsed: Value = serde_json::from_str(&commit.commit_data)?;
        let body = parsed
            .get("body")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("Invalid SEND commit structure"))?;
        let method_is = |action: &Value, name: &str| {
            action
                .get("method")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.eq_ignore_ascii_case(name))
        };
        if body.iter().any(|action| method_is(action, "invoke")) {
            anyhow::bail!("RECV rejected: {} was not recorded", which);
        }
        let send_action = body
            .iter()
            .filter(|action| method_is(action, "send"))
            .nth(index as usize)
            .ok_or_else(|| {
                if index == 0 {
                    anyhow::anyhow!("No SEND action found in commit {}", commit.commit_id)
                } else {
                    anyhow::anyhow!("No {} found", which)
                }
            })?;
        let send_value = send_action
            .get("value")
            .ok_or_else(|| anyhow::anyhow!("SEND action missing value"))?;
        let field = |name: &str| {
            send_value
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("SEND action missing {}", name))
        };
        Ok(SendRecord {
            send_commit_id: commit.commit_id.clone(),
            send_index: index,
            from_contract: commit.contract_id.clone(),
            asset_id: field("asset_id")?,
            to_contract: field("to_contract")?,
            amount: send_value
                .get("amount")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("SEND action missing amount"))?,
            asset_contract: send_value
                .get("asset_contract")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            memo: send_value.get("memo").filter(|m| !m.is_null()).cloned(),
        })
    }

    /// Evaluate a predicate and return the result as a proposition
    ///
    /// This method:
    /// 1. Parses the predicate path and arguments
    /// 2. Executes the predicate via PredicateExecutor
    /// 3. Returns the result as a string proposition (e.g., "+predicate_name" or "-predicate_name")
    pub async fn evaluate_predicate(
        &self,
        contract_id: &str,
        predicate_path: &str,
        args: Value,
        block_height: u64,
        timestamp: u64,
    ) -> Result<String> {
        self.evaluate_predicate_with_accepted_state_oracle_keys(
            contract_id,
            predicate_path,
            args,
            block_height,
            timestamp,
            &BTreeMap::new(),
        )
        .await
    }

    /// Evaluate a predicate while binding replay-bundle oracle evidence to the
    /// accepted state at the pending commit's parent.
    pub async fn evaluate_predicate_against_parent_replay_state(
        &self,
        contract_id: &str,
        parent_commit_id: Option<&str>,
        predicate_path: &str,
        args: Value,
        block_height: u64,
        timestamp: u64,
    ) -> Result<String> {
        let accepted_state_oracle_keys = self
            .accepted_state_oracle_keys_for_parent_chain(contract_id, parent_commit_id)
            .await?;
        self.evaluate_predicate_with_accepted_state_oracle_keys(
            contract_id,
            predicate_path,
            args,
            block_height,
            timestamp,
            &accepted_state_oracle_keys,
        )
        .await
    }

    /// Evaluate a predicate using replay-bundle evidence carried by the pending
    /// commit head plus accepted oracle keys from that commit's parent chain.
    pub async fn evaluate_predicate_against_pending_commit_evidence(
        &self,
        contract_id: &str,
        pending: &CommitFile,
        predicate_path: &str,
        args: Value,
        block_height: u64,
        timestamp: u64,
    ) -> Result<String> {
        let predicate_name = WasmModule::module_name_from_path(predicate_path)
            .ok_or_else(|| anyhow::anyhow!("Invalid predicate path: {}", predicate_path))?;
        let args = predicate_input_with_commit_replay_bundle(pending, &predicate_name, args)?;
        self.evaluate_predicate_against_parent_replay_state(
            contract_id,
            pending.head.parent.as_deref(),
            predicate_path,
            args,
            block_height,
            timestamp,
        )
        .await
    }

    async fn evaluate_predicate_with_accepted_state_oracle_keys(
        &self,
        contract_id: &str,
        predicate_path: &str,
        args: Value,
        block_height: u64,
        timestamp: u64,
        accepted_state_oracle_keys: &BTreeMap<String, String>,
    ) -> Result<String> {
        // Extract predicate name from path for proposition
        let predicate_name = WasmModule::module_name_from_path(predicate_path)
            .ok_or_else(|| anyhow::anyhow!("Invalid predicate path: {}", predicate_path))?;

        // Create context for predicate execution
        let context = PredicateContext {
            contract_id: contract_id.to_string(),
            block_height,
            timestamp,
        };

        // Execute the predicate
        let result = if accepted_state_oracle_keys.is_empty() {
            self.predicate_executor
                .evaluate_predicate(contract_id, predicate_path, args, context)
                .await?
        } else {
            self.predicate_executor
                .evaluate_predicate_with_oracle_replay_evidence(
                    contract_id,
                    predicate_path,
                    args,
                    context,
                    accepted_state_oracle_keys,
                )
                .await?
        };

        // Convert result to proposition string
        Ok(PredicateExecutor::result_to_proposition(
            &predicate_name,
            &result,
        ))
    }

    async fn accepted_state_oracle_keys_for_parent_chain(
        &self,
        contract_id: &str,
        parent_commit_id: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        let accepted_raw = {
            let ds = self.datastore.lock().await;
            crate::sequenced_rules::load_sequenced_parent_chain(&ds, contract_id, parent_commit_id)
                .await?
        };
        let accepted_files: Vec<CommitFile> =
            accepted_raw.iter().map(|(_, file)| file.clone()).collect();
        Ok(accepted_state_oracle_keys_from_commits(&accepted_files))
    }

    /// Process a POST action during consensus
    ///
    /// Stores a value at a specific path within the contract's namespace.
    /// The value is stored in the datastore with key: /contracts/{contract_id}{path}
    ///
    /// Special handling for .wasm extensions: uploads WASM modules to the datastore
    async fn process_post(
        &self,
        contract_id: &str,
        action: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        let path = action
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("POST action missing path"))?;

        let value = action
            .get("value")
            .ok_or_else(|| anyhow::anyhow!("POST action missing value"))?;

        // Check if this is a WASM upload (path ends with .wasm)
        if path.ends_with(".wasm") {
            return self.process_wasm_post(contract_id, path, value, staged);
        }

        // Convert value to string for storage
        let value_str = if value.is_string() {
            value.as_str().unwrap().to_string()
        } else if value.is_number() {
            value.to_string()
        } else if value.is_boolean() {
            value.as_bool().unwrap().to_string()
        } else {
            // For complex types, store as JSON string
            serde_json::to_string(value)?
        };

        // Store in datastore with key: /contracts/{contract_id}{path}
        let key = format!("/contracts/{}{}", contract_id, path);

        log::debug!("Staged POST: {} = {}", key, value_str);
        staged.data.push((key, value_str.as_bytes().to_vec()));

        Ok(StateChange::Posted {
            contract_id: contract_id.to_string(),
            path: path.to_string(),
            value: value_str,
        })
    }

    /// Process a REPOST action during consensus.
    ///
    /// Snapshot: dest path gets `value` if it matches the source contract's
    /// current value at `source_path`. Historical pin is recorded on the
    /// commit; the node KV store only has latest source state.
    async fn process_repost(
        &self,
        contract_id: &str,
        action: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        let spec = modality_common::contract_store::parse_repost_json(action)?;

        let ds = self.datastore.lock().await;
        Self::assert_repost_source_sequenced(&ds, &spec).await?;
        Self::assert_source_prefix_qc(
            &ds,
            &spec.source_contract,
            &spec.source_commit,
            Some(&spec.source_path),
            Some(&spec.value),
            "REPOST",
        )
        .await?;
        self.owe_cert_fee(&ds, &spec.source_contract, &spec.source_commit)
            .await?;
        let source_key = format!("/contracts/{}{}", spec.source_contract, spec.source_path);
        let source_value_opt = ds.get_string(&source_key).await?;
        let source_value = source_value_opt.ok_or_else(|| {
            anyhow::anyhow!(
                "REPOST rejected: path '{}' not found in source contract '{}'",
                spec.source_path,
                spec.source_contract
            )
        })?;

        let source_json = serde_json::from_str(&source_value)
            .unwrap_or_else(|_| serde_json::Value::String(source_value.clone()));
        if !modality_common::contract_store::json_values_equal(&source_json, &spec.value) {
            anyhow::bail!(
                "REPOST rejected: value does not match source contract's latest value at '{}'. \
                 Expected '{}', got '{}'",
                spec.source_path,
                &source_value[..source_value.len().min(100)],
                spec.value
            );
        }

        let store_key = format!("/contracts/{}{}", contract_id, spec.dest_path);
        let dest_bytes = match &spec.value {
            Value::String(s) => s.as_bytes().to_vec(),
            other => serde_json::to_vec(other)?,
        };
        staged.data.push((store_key, dest_bytes));

        log::info!(
            "REPOST validated: {}{} <- {}:{} @ {}",
            contract_id,
            spec.dest_path,
            spec.source_contract,
            spec.source_path,
            spec.source_commit
        );

        Ok(StateChange::Posted {
            contract_id: contract_id.to_string(),
            path: spec.dest_path,
            value: match spec.value {
                Value::String(s) => s,
                other => other.to_string(),
            },
        })
    }

    /// Process a WASM POST action (path ends with .wasm)
    ///
    /// The value should be an object with:
    /// - wasm_bytes: base64-encoded WASM binary
    /// - gas_limit: optional gas limit (defaults to DEFAULT_GAS_LIMIT)
    fn process_wasm_post(
        &self,
        contract_id: &str,
        path: &str,
        value: &Value,
        staged: &mut StagedWrites,
    ) -> Result<StateChange> {
        // Extract module name from path (e.g., "/validators/primary.wasm" -> "primary")
        let module_name = path
            .trim_end_matches(".wasm")
            .split('/')
            .next_back()
            .ok_or_else(|| anyhow::anyhow!("Invalid WASM path: {}", path))?;

        // Get WASM bytes (expect base64-encoded string or object with wasm_bytes field)
        let (wasm_base64, gas_limit) = if value.is_string() {
            // Simple string value is the base64-encoded WASM
            (value.as_str().unwrap(), DEFAULT_GAS_LIMIT)
        } else if value.is_object() {
            // Object with wasm_bytes and optional gas_limit
            let wasm_base64 = value
                .get("wasm_bytes")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("WASM POST missing wasm_bytes in value object"))?;
            let gas_limit = value
                .get("gas_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_GAS_LIMIT);
            (wasm_base64, gas_limit)
        } else {
            anyhow::bail!("WASM POST value must be base64 string or object with wasm_bytes");
        };

        // Decode base64
        use base64::{engine::general_purpose, Engine as _};
        let wasm_bytes = general_purpose::STANDARD
            .decode(wasm_base64)
            .map_err(|e| anyhow::anyhow!("Invalid base64 WASM bytes: {}", e))?;

        // Validate WASM module format
        WasmExecutor::validate_module(&wasm_bytes)
            .map_err(|e| anyhow::anyhow!("Invalid WASM module: {}", e))?;

        // Create timestamp
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();

        // Store WASM module in datastore
        let wasm_module = WasmModule::new(
            contract_id.to_string(),
            module_name.to_string(),
            wasm_bytes,
            gas_limit,
            created_at,
        );

        let sha256_hash = wasm_module.sha256_hash.clone();

        staged.wasm.push(wasm_module);

        log::info!(
            "Staged WASM module '{}' for contract {} via POST {}, hash: {}, gas_limit: {}",
            module_name,
            contract_id,
            path,
            &sha256_hash[..16],
            gas_limit
        );

        Ok(StateChange::WasmUploaded {
            contract_id: contract_id.to_string(),
            module_name: module_name.to_string(),
            sha256_hash,
            gas_limit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_post_action_processing() {
        // Create in-memory datastore
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));

        let processor = ContractProcessor::new(datastore.clone());

        // Create a commit with POST actions
        let commit_data = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/network/name.text",
                    "value": "testnet"
                },
                {
                    "method": "post",
                    "path": "/network/difficulty.number",
                    "value": "100"
                },
                {
                    "method": "post",
                    "path": "/network/sequencers/0.text",
                    "value": "12D3KooWTest123"
                }
            ],
            "head": {}
        });

        let commit_data_str = serde_json::to_string(&commit_data).unwrap();
        let contract_id = "test_contract_123";
        let commit_id = "test_commit_456";

        // Process the commit
        let result = processor
            .process_commit(contract_id, commit_id, &commit_data_str)
            .await;
        assert!(result.is_ok(), "Failed to process commit: {:?}", result);

        let state_changes = result.unwrap();
        assert_eq!(state_changes.len(), 3, "Should have 3 state changes");

        // Verify all state changes are Posted
        for change in &state_changes {
            match change {
                StateChange::Posted { path, value, .. } => {
                    println!("Posted: {} = {}", path, value);
                }
                _ => panic!("Expected Posted state change"),
            }
        }

        // Verify values are stored in datastore
        let ds = datastore.lock().await;

        let name = ds
            .get_string(&format!("/contracts/{}/network/name.text", contract_id))
            .await
            .unwrap();
        assert_eq!(name, Some("testnet".to_string()));

        let difficulty = ds
            .get_string(&format!(
                "/contracts/{}/network/difficulty.number",
                contract_id
            ))
            .await
            .unwrap();
        assert_eq!(difficulty, Some("100".to_string()));

        let sequencer = ds
            .get_string(&format!(
                "/contracts/{}/network/sequencers/0.text",
                contract_id
            ))
            .await
            .unwrap();
        assert_eq!(sequencer, Some("12D3KooWTest123".to_string()));
    }

    #[tokio::test]
    async fn test_post_with_complex_value() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));

        let processor = ContractProcessor::new(datastore.clone());

        // Test with complex JSON value
        let commit_data = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/config/metadata.json",
                    "value": {
                        "version": "1.0",
                        "features": ["mining", "consensus"]
                    }
                }
            ],
            "head": {}
        });

        let commit_data_str = serde_json::to_string(&commit_data).unwrap();
        let result = processor
            .process_commit("contract1", "commit1", &commit_data_str)
            .await;

        assert!(result.is_ok());

        // Verify JSON value is stored as string
        let ds = datastore.lock().await;
        let value = ds
            .get_string("/contracts/contract1/config/metadata.json")
            .await
            .unwrap();

        assert!(value.is_some());
        let value_str = value.unwrap();
        assert!(value_str.contains("version"));
        assert!(value_str.contains("1.0"));
    }

    #[tokio::test]
    async fn test_wasm_post_simple_string() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));

        let processor = ContractProcessor::new(datastore.clone());

        // Create a minimal WASM module
        let minimal_wasm = vec![
            0x00, 0x61, 0x73, 0x6d, // Magic number
            0x01, 0x00, 0x00, 0x00, // Version
        ];
        let wasm_base64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &minimal_wasm);

        // Test WASM upload via POST with .wasm extension (simple string value)
        let commit_data = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/validators/primary.wasm",
                    "value": wasm_base64
                }
            ],
            "head": {}
        });

        let commit_data_str = serde_json::to_string(&commit_data).unwrap();
        let result = processor
            .process_commit("contract1", "commit1", &commit_data_str)
            .await;

        assert!(
            result.is_ok(),
            "Failed to process WASM POST: {:?}",
            result.err()
        );

        let state_changes = result.unwrap();
        assert_eq!(state_changes.len(), 1);

        // Verify it's a WASM uploaded state change
        match &state_changes[0] {
            StateChange::WasmUploaded {
                contract_id,
                module_name,
                sha256_hash,
                gas_limit,
            } => {
                assert_eq!(contract_id, "contract1");
                assert_eq!(module_name, "primary");
                assert!(!sha256_hash.is_empty());
                assert_eq!(*gas_limit, DEFAULT_GAS_LIMIT);
            }
            _ => panic!("Expected WasmUploaded state change"),
        }

        // Verify WASM module is stored in datastore
        let ds = datastore.lock().await;
        let mut keys = std::collections::HashMap::new();
        keys.insert("contract_id".to_string(), "contract1".to_string());
        keys.insert("module_name".to_string(), "primary".to_string());

        let stored_module =
            WasmModule::find_by_contract_and_path_multi(&ds, "contract1", "/_code/primary.wasm")
                .await
                .unwrap();
        assert!(stored_module.is_some());

        let module = stored_module.unwrap();
        assert_eq!(module.wasm_bytes, minimal_wasm);
        assert!(module.verify_hash());
    }

    #[tokio::test]
    async fn test_wasm_post_with_object() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));

        let processor = ContractProcessor::new(datastore.clone());

        let minimal_wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let wasm_base64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &minimal_wasm);

        // Test WASM upload via POST with object value including gas_limit
        let commit_data = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/custom/logic.wasm",
                    "value": {
                        "wasm_bytes": wasm_base64,
                        "gas_limit": 5_000_000
                    }
                }
            ],
            "head": {}
        });

        let commit_data_str = serde_json::to_string(&commit_data).unwrap();
        let result = processor
            .process_commit("contract1", "commit1", &commit_data_str)
            .await;

        assert!(result.is_ok());

        let state_changes = result.unwrap();
        match &state_changes[0] {
            StateChange::WasmUploaded {
                module_name,
                gas_limit,
                ..
            } => {
                assert_eq!(module_name, "logic");
                assert_eq!(*gas_limit, 5_000_000);
            }
            _ => panic!("Expected WasmUploaded state change"),
        }
    }

    #[tokio::test]
    async fn test_repost_rejected_if_source_commit_missing() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore);

        let commit_data = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "secret",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "unsequenced-commit"
            }],
            "head": {}
        });

        let err = processor
            .process_commit("dest", "dest-commit", &commit_data.to_string())
            .await
            .expect_err("unsequenced source must be rejected");
        assert!(
            err.to_string().contains("was not found"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_repost_rejected_if_source_commit_not_sequenced() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        {
            let ds = datastore.lock().await;
            Commit {
                contract_id: "src".to_string(),
                commit_id: "src-commit".to_string(),
                commit_data: "{}".to_string(),
                timestamp: 1,
                in_batch: None,
            }
            .save_to_final(&ds)
            .await
            .unwrap();
        }
        let processor = ContractProcessor::new(datastore);

        let commit_data = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "secret",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "src-commit"
            }],
            "head": {}
        });

        let err = processor
            .process_commit("dest", "dest-commit", &commit_data.to_string())
            .await
            .expect_err("unsequenced source must be rejected");
        assert!(
            err.to_string().contains("has not been sequenced"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_repost_accepted_when_source_is_sequenced() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let source_post = serde_json::json!({
            "body": [{
                "method": "post",
                "path": "/hello.text",
                "value": "from source"
            }],
            "head": {}
        });
        processor
            .process_commit("src", "src-commit", &source_post.to_string())
            .await
            .unwrap();
        {
            let ds = datastore.lock().await;
            let keys = [
                ("contract_id".to_string(), "src".to_string()),
                ("commit_id".to_string(), "src-commit".to_string()),
            ]
            .into_iter()
            .collect();
            let mut source = Commit::find_one_multi(&ds, keys).await.unwrap().unwrap();
            source.in_batch = Some("cert-1".to_string());
            source.save_to_final(&ds).await.unwrap();
        }

        let dest_repost = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "from source",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "src-commit"
            }],
            "head": {}
        });
        let changes = processor
            .process_commit("dest", "dest-commit", &dest_repost.to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);

        let ds = datastore.lock().await;
        let copied = ds
            .get_string("/contracts/dest/reposts/src/hello.text")
            .await
            .unwrap();
        assert_eq!(copied, Some("from source".to_string()));
    }

    #[tokio::test]
    async fn test_repost_requires_prefix_cert_when_flag_set() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        {
            let ds = datastore.lock().await;
            ds.load_network_config(&serde_json::json!({
                "repost_requires_validator_cert": true,
                "validators": ["peer1"]
            }))
            .await
            .unwrap();
        }
        let processor = ContractProcessor::new(datastore.clone());
        let source_post = serde_json::json!({
            "body": [{
                "method": "post",
                "path": "/hello.text",
                "value": "from source"
            }],
            "head": {}
        });
        processor
            .process_commit("src", "src-commit", &source_post.to_string())
            .await
            .unwrap();
        {
            let ds = datastore.lock().await;
            let keys = [
                ("contract_id".to_string(), "src".to_string()),
                ("commit_id".to_string(), "src-commit".to_string()),
            ]
            .into_iter()
            .collect();
            let mut source = Commit::find_one_multi(&ds, keys).await.unwrap().unwrap();
            source.in_batch = Some("cert-1".to_string());
            source.save_to_final(&ds).await.unwrap();
        }

        let dest_repost = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "from source",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "src-commit"
            }],
            "head": {}
        });
        let err = processor
            .process_commit("dest", "dest-commit", &dest_repost.to_string())
            .await
            .expect_err("missing prefix_cert must fail");
        assert!(
            err.to_string().contains("missing prefix_cert"),
            "unexpected error: {err}"
        );

        {
            let ds = datastore.lock().await;
            let digest = crate::prefix_cert::build_prefix_from_store(&ds, "src", "src-commit")
                .await
                .unwrap()
                .1;
            ds.save_prefix_cert(&serde_json::json!({
                "type": "prefix_cert",
                "source_contract": "src",
                "through_commit": "src-commit",
                "prefix_digest": digest,
                "source_path": "/hello.text",
                "value": "from source",
                "validator_peer_id": "peer1",
                "gas_used": 1,
                "fee_quoted": 0
            }))
            .unwrap();
        }
        let changes = processor
            .process_commit("dest", "dest-commit-2", &dest_repost.to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
    }

    fn prefix_cert_json(peer: &str, digest: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "prefix_cert",
            "source_contract": "src",
            "through_commit": "src-commit",
            "prefix_digest": digest,
            "source_path": "/hello.text",
            "value": "from source",
            "validator_peer_id": peer,
            "gas_used": 1,
            "fee_quoted": 0
        })
    }

    async fn sequenced_source_named(
        datastore: &Arc<Mutex<DatastoreManager>>,
        named: &[&str],
    ) -> ContractProcessor {
        {
            let ds = datastore.lock().await;
            ds.load_network_config(&serde_json::json!({
                "repost_requires_validator_cert": true,
                "validators": named
            }))
            .await
            .unwrap();
        }
        let processor = ContractProcessor::new(datastore.clone());
        processor
            .process_commit(
                "src",
                "src-commit",
                &serde_json::json!({
                    "body": [{
                        "method": "post",
                        "path": "/hello.text",
                        "value": "from source"
                    }],
                    "head": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        {
            let ds = datastore.lock().await;
            let keys = [
                ("contract_id".to_string(), "src".to_string()),
                ("commit_id".to_string(), "src-commit".to_string()),
            ]
            .into_iter()
            .collect();
            let mut source = Commit::find_one_multi(&ds, keys).await.unwrap().unwrap();
            source.in_batch = Some("cert-1".to_string());
            source.save_to_final(&ds).await.unwrap();
        }
        processor
    }

    #[tokio::test]
    async fn test_repost_requires_two_of_three_named_certs() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = sequenced_source_named(&datastore, &["peer1", "peer2", "peer3"]).await;
        let dest_repost = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "from source",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "src-commit"
            }],
            "head": {}
        });
        let digest = {
            let ds = datastore.lock().await;
            crate::prefix_cert::build_prefix_from_store(&ds, "src", "src-commit")
                .await
                .unwrap()
                .1
        };
        {
            let ds = datastore.lock().await;
            ds.save_prefix_cert(&prefix_cert_json("peer1", &digest))
                .unwrap();
        }
        let err = processor
            .process_commit("dest", "dest-one-cert", &dest_repost.to_string())
            .await
            .expect_err("one of three certs must fail QC");
        assert!(err.to_string().contains("missing prefix_cert"));

        {
            let ds = datastore.lock().await;
            ds.save_prefix_cert(&prefix_cert_json("peer2", &digest))
                .unwrap();
        }
        let changes = processor
            .process_commit("dest", "dest-two-certs", &dest_repost.to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
    }

    #[tokio::test]
    async fn test_repost_conflicting_digests_do_not_form_qc() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = sequenced_source_named(&datastore, &["peer1", "peer2", "peer3"]).await;
        let dest_repost = serde_json::json!({
            "body": [{
                "method": "repost",
                "path": "/reposts/src/hello.text",
                "value": "from source",
                "source_contract": "src",
                "source_path": "/hello.text",
                "source_commit": "src-commit"
            }],
            "head": {}
        });
        let digest = {
            let ds = datastore.lock().await;
            crate::prefix_cert::build_prefix_from_store(&ds, "src", "src-commit")
                .await
                .unwrap()
                .1
        };
        {
            let ds = datastore.lock().await;
            ds.save_prefix_cert(&prefix_cert_json("peer1", &digest))
                .unwrap();
            ds.save_prefix_cert(&prefix_cert_json("peer2", "deadbeef"))
                .unwrap();
        }
        let err = processor
            .process_commit("dest", "dest-conflict", &dest_repost.to_string())
            .await
            .expect_err("conflicting digests must not form a QC");
        assert!(err.to_string().contains("missing prefix_cert"));
    }

    async fn setup_mod_send(
        datastore: &Arc<Mutex<DatastoreManager>>,
        require_cert: bool,
        named: &[&str],
    ) -> ContractProcessor {
        {
            let ds = datastore.lock().await;
            ds.load_network_config(&serde_json::json!({
                "repost_requires_validator_cert": require_cert,
                "validators": named
            }))
            .await
            .unwrap();
        }
        let processor = ContractProcessor::new(datastore.clone());
        processor
            .process_commit(
                "alice",
                "create-mod",
                &serde_json::json!({
                    "body": [{
                        "method": "create",
                        "value": {
                            "asset_id": "MOD",
                            "quantity": 1000,
                            "divisibility": 1
                        }
                    }],
                    "head": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        processor
            .process_commit(
                "alice",
                "send-mod",
                &serde_json::json!({
                    "body": [{
                        "method": "send",
                        "value": {
                            "asset_id": "MOD",
                            "to_contract": "bob",
                            "amount": 100
                        }
                    }],
                    "head": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        {
            let ds = datastore.lock().await;
            let keys = [
                ("contract_id".to_string(), "alice".to_string()),
                ("commit_id".to_string(), "send-mod".to_string()),
            ]
            .into_iter()
            .collect();
            let mut send = Commit::find_one_multi(&ds, keys).await.unwrap().unwrap();
            send.in_batch = Some("send-batch".to_string());
            send.save_to_final(&ds).await.unwrap();
        }
        processor
    }

    fn recv_mod_json() -> serde_json::Value {
        serde_json::json!({
            "body": [{
                "method": "recv",
                "value": { "send_commit_id": "send-mod" }
            }],
            "head": {}
        })
    }

    #[tokio::test]
    async fn test_recv_rejected_if_send_not_sequenced() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        processor
            .process_commit(
                "alice",
                "create-mod",
                &serde_json::json!({
                    "body": [{
                        "method": "create",
                        "value": { "asset_id": "MOD", "quantity": 100, "divisibility": 1 }
                    }],
                    "head": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        processor
            .process_commit(
                "alice",
                "send-mod",
                &serde_json::json!({
                    "body": [{
                        "method": "send",
                        "value": { "asset_id": "MOD", "to_contract": "bob", "amount": 10 }
                    }],
                    "head": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        let err = processor
            .process_commit("bob", "recv-mod", &recv_mod_json().to_string())
            .await
            .expect_err("unsequenced SEND must fail RECV");
        assert!(err.to_string().contains("has not been sequenced"));
    }

    #[tokio::test]
    async fn test_recv_requires_prefix_cert_when_flag_set() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = setup_mod_send(&datastore, true, &["peer1"]).await;
        let err = processor
            .process_commit("bob", "recv-missing", &recv_mod_json().to_string())
            .await
            .expect_err("missing prefix_cert QC must fail RECV");
        assert!(err.to_string().contains("missing prefix_cert"));

        {
            let ds = datastore.lock().await;
            let digest = crate::prefix_cert::build_prefix_from_store(&ds, "alice", "send-mod")
                .await
                .unwrap()
                .1;
            ds.save_prefix_cert(&serde_json::json!({
                "type": "prefix_cert",
                "source_contract": "alice",
                "through_commit": "send-mod",
                "prefix_digest": digest,
                "validator_peer_id": "peer1",
                "gas_used": 1,
                "fee_quoted": 0
            }))
            .unwrap();
        }
        let changes = processor
            .process_commit("bob", "recv-ok", &recv_mod_json().to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
    }

    #[tokio::test]
    async fn test_recv_without_cert_when_flag_false() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = setup_mod_send(&datastore, false, &["peer1"]).await;
        let changes = processor
            .process_commit("bob", "recv-ok", &recv_mod_json().to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
    }

    const FIRST_CONTRACT_MODEL: &str = r#"
model FirstContract {
  initial q0
  q0 --> q1: +POST
  q1 --> q1: +POST +signed_by(/parties/alice.id)
  q1 --> q1: +POST +signed_by(/parties/bob.id)
}
"#;

    fn bootstrap_commit_json() -> serde_json::Value {
        serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/parties/alice.id",
                    "value": "alice_key"
                },
                {
                    "method": "post",
                    "path": "/parties/bob.id",
                    "value": "bob_key"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": FIRST_CONTRACT_MODEL
                }
            ],
            "head": {}
        })
    }

    async fn sequence_commit(
        processor: &ContractProcessor,
        datastore: &Arc<Mutex<DatastoreManager>>,
        contract_id: &str,
        commit_id: &str,
        commit_data: &str,
        batch: &str,
    ) {
        processor
            .process_commit(contract_id, commit_id, commit_data)
            .await
            .unwrap();
        let ds = datastore.lock().await;
        let keys = [
            ("contract_id".to_string(), contract_id.to_string()),
            ("commit_id".to_string(), commit_id.to_string()),
        ]
        .into_iter()
        .collect();
        let mut commit = Commit::find_one_multi(&ds, keys).await.unwrap().unwrap();
        commit.in_batch = Some(batch.to_string());
        commit.save_to_final(&ds).await.unwrap();
    }

    #[tokio::test]
    async fn replay_predicate_state_derives_oracle_keys_from_sequenced_parent_chain() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let install_oracles = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "post",
                    "path": "/oracles/backup.id",
                    "value": "backup-key"
                },
                {
                    "method": "post",
                    "path": "/not-oracles/delivery.id",
                    "value": "ignored-key"
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "oracle-install",
            &install_oracles.to_string(),
            "batch-1",
        )
        .await;

        let update_oracles = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v2"
                },
                {
                    "method": "delete",
                    "path": "/oracles/backup.id",
                    "value": null
                }
            ],
            "head": {
                "parent": "oracle-install"
            }
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "oracle-update",
            &update_oracles.to_string(),
            "batch-2",
        )
        .await;

        let keys = processor
            .accepted_state_oracle_keys_for_parent_chain("c1", Some("oracle-update"))
            .await
            .unwrap();
        assert_eq!(
            keys.get("/oracles/delivery.id").map(String::as_str),
            Some("delivery-key-v2")
        );
        assert!(!keys.contains_key("/oracles/backup.id"));
        assert!(!keys.contains_key("/not-oracles/delivery.id"));

        let empty = processor
            .accepted_state_oracle_keys_for_parent_chain("c1", None)
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn parent_replay_state_rejects_malformed_oracle_bundle_input_before_wasm_lookup() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let install_oracle = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "oracle-install",
            &install_oracle.to_string(),
            "batch-1",
        )
        .await;

        let err = processor
            .evaluate_predicate_against_parent_replay_state(
                "c1",
                Some("oracle-install"),
                "/_code/oracle_attests.wasm",
                Value::String("not an object".to_string()),
                7,
                1700000000,
            )
            .await
            .expect_err("replay-bound oracle predicate input must fail closed");

        assert!(
            err.to_string()
                .contains("oracle_attests replay evidence requires object predicate input"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string().contains("WASM module not found"),
            "malformed replay input should fail before WASM lookup: {err}"
        );
    }

    #[tokio::test]
    async fn pending_commit_replay_bundle_input_is_bound_before_wasm_lookup() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let pending = crate::sequenced_rules::parse_commit_file(
            &serde_json::json!({
                "body": [],
                "head": {
                    "replay_bundles": {
                        "oracle_attests": {
                            "replay_bundle_json": "{\"predicate\":\"oracle_attests\"}"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let err = processor
            .evaluate_predicate_against_pending_commit_evidence(
                "c1",
                &pending,
                "/_code/oracle_attests.wasm",
                Value::String("not an object".to_string()),
                7,
                1700000000,
            )
            .await
            .expect_err("replay-bundle predicate input must fail closed");

        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle evidence requires object predicate input"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string().contains("WASM module not found"),
            "malformed replay input should fail before WASM lookup: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_accepts_checked_oracle_replay_bundle_transition_evidence() {
        const ORACLE_PUBKEY: &str =
            "0309b225437690232614050126094fe8138366408ca8426464e35ca3e21803b3";
        const ORACLE_SIGNATURE: &str =
            "adb980e233e510acbbafa86d6f469dc2aa85b6177228f38511ed1a97e0e96869b7aa8d0a62ab616a182a6cfec7b80f070069ee4b1a454f405634dad2f7a26a09";
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": ORACLE_PUBKEY
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{{\"oracle_pubkey\":\"{ORACLE_PUBKEY}\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"{ORACLE_SIGNATURE}\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let changes = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect("checked oracle replay bundle should satisfy transition predicate");

        assert!(
            changes.iter().any(|change| matches!(
                change,
                StateChange::Posted {
                    path,
                    value,
                    ..
                } if path == "/deliveries/123/status.text" && value == "delivered"
            )),
            "accepted oracle replay bundle should apply pending POST: {changes:?}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_forged_signature() {
        const ORACLE_PUBKEY: &str =
            "0309b225437690232614050126094fe8138366408ca8426464e35ca3e21803b3";
        const FORGED_ORACLE_SIGNATURE: &str =
            "bdb980e233e510acbbafa86d6f469dc2aa85b6177228f38511ed1a97e0e96869b7aa8d0a62ab616a182a6cfec7b80f070069ee4b1a454f405634dad2f7a26a09";
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": ORACLE_PUBKEY
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{{\"oracle_pubkey\":\"{ORACLE_PUBKEY}\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"{FORGED_ORACLE_SIGNATURE}\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("forged oracle signature must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle attestation signature does not verify"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "forged-signature evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_malformed_signature_hex() {
        const ORACLE_PUBKEY: &str =
            "0309b225437690232614050126094fe8138366408ca8426464e35ca3e21803b3";
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": ORACLE_PUBKEY
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{{\"oracle_pubkey\":\"{ORACLE_PUBKEY}\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"not-hex\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("malformed oracle signature must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle attestation signature is not valid hex"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "malformed-signature evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_malformed_oracle_pubkey_hex() {
        const MALFORMED_ORACLE_PUBKEY: &str = "not-hex";
        const ORACLE_SIGNATURE: &str =
            "adb980e233e510acbbafa86d6f469dc2aa85b6177228f38511ed1a97e0e96869b7aa8d0a62ab616a182a6cfec7b80f070069ee4b1a454f405634dad2f7a26a09";
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": MALFORMED_ORACLE_PUBKEY
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{{\"oracle_pubkey\":\"{MALFORMED_ORACLE_PUBKEY}\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"{ORACLE_SIGNATURE}\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("malformed oracle public key must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation oracle_pubkey is not valid hex"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "malformed-oracle-pubkey evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_reports_pending_oracle_replay_bundle_transition_evidence() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"hash_matches\"}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("invalid replay bundle evidence must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("predicate mismatch for oracle_attests: bundle declares hash_matches"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_reports_incomplete_oracle_replay_bundle_transition_evidence() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\"}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("incomplete replay bundle evidence must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle is missing positive integer max_age_seconds"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "incomplete evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_claim_mismatch() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"damaged\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("claim-mismatched replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation claim damaged does not match predicate argument delivered"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "claim-mismatched evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_value_mismatch() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"false\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":{timestamp},\"signature\":\"sig\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("value-mismatched replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation value false does not match predicate argument true"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "value-mismatched evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_stale_oracle_key() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v0\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("stale-key replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation oracle_pubkey delivery-key-v0 does not match accepted state at /oracles/delivery.id (delivery-key-v1)"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "stale-key evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_wrong_oracle_namespace() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/not-oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("wrong-namespace replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation oracle_path /not-oracles/delivery.id is outside the /oracles/**/*.id accepted-state oracle key namespace"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "wrong-namespace evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_oracle_path_mismatch() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/backdoor.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":{timestamp},\"signature\":\"sig\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("wrong-oracle-path replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation oracle_path /oracles/backdoor.id does not match predicate argument /oracles/delivery.id"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "wrong-oracle-path evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_missing_accepted_oracle_key() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/setup/ready",
                    "value": true
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let replay_bundle_json = format!(
            "{{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":{timestamp},\"signature\":\"sig\"}}}}"
        );
        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": replay_bundle_json
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("missing accepted oracle key must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation oracle_path /oracles/delivery.id is not present in accepted state"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "missing accepted oracle key must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_wrong_contract_id() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"other-contract\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("wrong-contract replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation contract_id other-contract does not match contract c1"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "wrong-contract evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_nonpositive_timestamp() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":0,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err(
                "nonpositive-timestamp replay bundle must not satisfy transition predicate",
            );

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation is missing positive integer timestamp"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "nonpositive-timestamp evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_empty_signature() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("empty-signature replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation is missing non-empty string signature"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "empty-signature evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_blank_signature() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"   \"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("blank-signature replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation is missing non-empty string signature"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "blank-signature evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_extra_attestation_field() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\",\"source\":\"sensor-1\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("extra-field replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle attestation has unexpected field source"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "extra-field evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_future_timestamp() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":4102444800,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("future-timestamp replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle attestation timestamp 4102444800 is in the future relative to validator timestamp"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "future-timestamp evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_expired_timestamp() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":60,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"delivery-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("expired replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle attestation is too old:"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("seconds (max 60)"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "expired evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_noncanonical_oracle_replay_bundle() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\n  \"predicate\": \"oracle_attests\",\n  \"max_age_seconds\": 1000000000,\n  \"attestation\": {\n    \"oracle_pubkey\": \"delivery-key-v1\",\n    \"oracle_path\": \"/oracles/delivery.id\",\n    \"claim\": \"delivered\",\n    \"value\": \"true\",\n    \"contract_id\": \"c1\",\n    \"pending_commit_hash\": \"delivery-pending\",\n    \"timestamp\": 1700000000,\n    \"signature\": \"sig\"\n  }\n}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("noncanonical replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string()
                .contains("oracle_attests replay bundle is not canonical JSON bytes"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "noncanonical evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn process_commit_rejects_oracle_replay_bundle_pending_hash_mismatch() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());

        let model = r#"
model DeliveryOracle {
  initial q0
  q0 --> active: +POST
  active --> active: +POST +oracle_attests(/oracles/delivery.id, "delivered", "true")
}
"#;
        let bootstrap = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/oracles/delivery.id",
                    "value": "delivery-key-v1"
                },
                {
                    "method": "model",
                    "path": "/model/default.modality",
                    "value": model
                }
            ],
            "head": {}
        });
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap.to_string(),
            "batch-1",
        )
        .await;

        let pending = serde_json::json!({
            "body": [
                {
                    "method": "post",
                    "path": "/deliveries/123/status.text",
                    "value": "delivered"
                }
            ],
            "head": {
                "parent": "bootstrap",
                "replay_bundles": {
                    "oracle_attests": {
                        "replay_bundle_json": "{\"predicate\":\"oracle_attests\",\"max_age_seconds\":1000000000,\"attestation\":{\"oracle_pubkey\":\"delivery-key-v1\",\"oracle_path\":\"/oracles/delivery.id\",\"claim\":\"delivered\",\"value\":\"true\",\"contract_id\":\"c1\",\"pending_commit_hash\":\"other-pending\",\"timestamp\":1700000000,\"signature\":\"sig\"}}"
                    }
                }
            }
        });

        let err = processor
            .process_commit("c1", "delivery-pending", &pending.to_string())
            .await
            .expect_err("wrong-hash replay bundle must not satisfy transition predicate");

        assert!(
            err.to_string().contains("invalid replay bundle evidence"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains(
                "oracle_attests replay bundle attestation pending_commit_hash other-pending does not match pending commit delivery-pending"
            ),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string()
                .contains("not yet promoted to local transition acceptance"),
            "wrong-hash evidence must not be reported as merely unpromoted: {err}"
        );
    }

    #[tokio::test]
    async fn sequenced_apply_rejects_unsigned_commit_local_verify_would_reject() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap_commit_json().to_string(),
            "batch-bootstrap",
        )
        .await;

        let unsigned = serde_json::json!({
            "body": [{
                "method": "post",
                "path": "/notes/unsigned.text",
                "value": "unsigned"
            }],
            "head": { "parent": "bootstrap" }
        });
        let err = processor
            .process_commit("c1", "unsigned", &unsigned.to_string())
            .await
            .expect_err("unsigned post must be rejected on sequenced apply");
        assert!(
            err.to_string()
                .contains("missing +signed_by(/parties/alice.id)"),
            "unexpected error: {err}"
        );

        {
            let ds = datastore.lock().await;
            let posted = ds
                .get_data_by_key("/contracts/c1/notes/unsigned.text")
                .await
                .unwrap();
            assert!(posted.is_none(), "rejected commit must not post state");
            let keys = [
                ("contract_id".to_string(), "c1".to_string()),
                ("commit_id".to_string(), "unsigned".to_string()),
            ]
            .into_iter()
            .collect();
            assert!(
                Commit::find_one_multi(&ds, keys).await.unwrap().is_none(),
                "rejected commit must not be saved by process_commit"
            );
        }
    }

    #[tokio::test]
    async fn sequenced_apply_accepts_signed_commit_local_verify_would_accept() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap_commit_json().to_string(),
            "batch-bootstrap",
        )
        .await;

        let signed = serde_json::json!({
            "body": [{
                "method": "post",
                "path": "/notes/signed.text",
                "value": "signed"
            }],
            "head": {
                "parent": "bootstrap",
                "signatures": { "alice_key": "sig" }
            }
        });
        let changes = processor
            .process_commit("c1", "signed", &signed.to_string())
            .await
            .unwrap();
        assert_eq!(changes.len(), 1);
        {
            let ds = datastore.lock().await;
            let posted = ds
                .get_data_by_key("/contracts/c1/notes/signed.text")
                .await
                .unwrap()
                .expect("accepted commit must post state");
            assert_eq!(String::from_utf8(posted).unwrap(), "signed");
        }
    }

    const SLIPPED_ESCROW: &str = r#"export default model {
  start --> open: +MODEL
  open --> open: +post_to_path(/escrow/paid.num)
  open --> released: +signed_by(/parties/alice.id) +num_gte(/escrow/paid.num,"100")
  open --> refunded: +signed_by(/parties/bob.id) +num_lt(/escrow/paid.num,"100") +num_gte(/escrow/paid.num,"100")
}
"#;

    fn slipped_escrow_json() -> serde_json::Value {
        serde_json::json!({
            "body": [
                { "method": "post", "path": "/parties/alice.id", "value": "12D3KooWJphEzmzQvM5Zg4AhoGRw2CVMXoGb7uJPYBb4wFVJaNye" },
                { "method": "post", "path": "/parties/bob.id", "value": "12D3KooWGUtSRUYxP3vQS8qWn6YWWvoDXvWKPAebDn5ooKuxpJb2" },
                { "method": "model", "path": "/model/default.modality", "value": SLIPPED_ESCROW }
            ],
            "head": {}
        })
    }

    async fn processor_on_network(
        network_config: serde_json::Value,
    ) -> (ContractProcessor, Arc<Mutex<DatastoreManager>>) {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        datastore
            .lock()
            .await
            .load_network_config(&network_config)
            .await
            .unwrap();
        (ContractProcessor::new(datastore.clone()), datastore)
    }

    #[tokio::test]
    async fn network_theory_v2_refuses_a_model_with_a_dead_edge() {
        let (v0, _) = processor_on_network(serde_json::json!({})).await;
        v0.process_commit("c1", "escrow", &slipped_escrow_json().to_string())
            .await
            .expect("V0, the default, accepts the dead edge");

        let (v2, datastore) =
            processor_on_network(serde_json::json!({ "predicate_theory_version": "v2" })).await;
        let err = v2
            .process_commit("c1", "escrow", &slipped_escrow_json().to_string())
            .await
            .expect_err("V2 refuses the dead edge");
        let text = err.to_string();
        assert!(
            text.contains("no commit can take (predicate theory V2)")
                && text.contains("open --> refunded"),
            "unexpected error: {text}"
        );
        let ds = datastore.lock().await;
        assert!(ds
            .get_data_by_key("/contracts/c1/parties/alice.id")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn network_theory_v1_is_withdrawn() {
        let (processor, _) =
            processor_on_network(serde_json::json!({ "predicate_theory_version": "v1" })).await;
        let err = processor
            .process_commit("c1", "bootstrap", &bootstrap_commit_json().to_string())
            .await
            .expect_err("v1 accepts rules some runs break");
        assert!(
            err.to_string().contains("v1 is withdrawn"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn network_theory_v3_runs_v2s_checks() {
        let (processor, _) =
            processor_on_network(serde_json::json!({ "predicate_theory_version": "v3" })).await;
        let err = processor
            .process_commit("c1", "bootstrap", &bootstrap_commit_json().to_string())
            .await
            .expect_err("the fixture's keys are not Modality IDs");
        assert!(
            err.to_string().contains("Invalid Modality ID"),
            "v3 is known and checks commits as v2 does: {err}"
        );
    }

    #[tokio::test]
    async fn network_theory_unknown_to_this_build_refuses_every_commit() {
        let (processor, _) =
            processor_on_network(serde_json::json!({ "predicate_theory_version": "v9" })).await;
        let err = processor
            .process_commit("c1", "bootstrap", &bootstrap_commit_json().to_string())
            .await
            .expect_err("an unknown version must not fall back to V0");
        assert!(
            err.to_string().contains("upgrade this node"),
            "unexpected error: {err}"
        );
    }

    fn note_commit(gas_limit: Option<u64>) -> String {
        let mut head = serde_json::json!({});
        if let Some(limit) = gas_limit {
            head["gas_limit"] = limit.into();
        }
        serde_json::json!({
            "body": [{"method": "post", "path": "/notes/a.text", "value": "hello"}],
            "head": head
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_commit_records_its_gas_and_is_held_to_its_limit() {
        let (metered, ds) = processor_on_network(serde_json::json!({"gas_schedule": "v1"})).await;
        metered
            .process_commit("c1", "a", &note_commit(None))
            .await
            .unwrap();
        let gas = recorded_gas(&*ds.lock().await, "c1", "a")
            .await
            .unwrap()
            .unwrap();
        assert!(gas.apply >= modality_common::gas::SCHEDULE_V1.base && gas.ordering > 0);

        let err = metered
            .process_commit("c2", "b", &note_commit(Some(100)))
            .await
            .expect_err("100 gas does not cover the base cost");
        assert!(err.to_string().contains("out of gas"), "{err}");
        assert!(recorded_gas(&*ds.lock().await, "c2", "b")
            .await
            .unwrap()
            .is_none());

        let (unmetered, ds) = processor_on_network(serde_json::json!({})).await;
        unmetered
            .process_commit("c2", "b", &note_commit(Some(100)))
            .await
            .expect("a network with no schedule meters but enforces nothing");
        assert!(recorded_gas(&*ds.lock().await, "c2", "b")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn a_program_runs_only_on_the_gas_its_commit_has_left() {
        let spin = wat::parse_str(
            r#"(module (memory (export "memory") 1)
                 (func (export "alloc") (param i32) (result i32) i32.const 0)
                 (func (export "execute") (param i32 i32) (result i32) (loop br 0) i32.const 0))"#,
        )
        .unwrap();
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &spin);
        let (processor, datastore) =
            processor_on_network(serde_json::json!({"gas_schedule": "v1"})).await;
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "boot",
            &serde_json::json!({
                "body": [{"method": "post", "path": "/__programs__/spin.wasm", "value": b64}],
                "head": {}
            })
            .to_string(),
            "batch-boot",
        )
        .await;
        let started = std::time::Instant::now();
        let err = processor
            .process_commit(
                "c1",
                "spin",
                &serde_json::json!({
                    "body": [{"method": "invoke", "path": "/__programs__/spin.wasm", "value": {"args": {}}}],
                    "head": {"parent": "boot", "gas_limit": 200_000}
                })
                .to_string(),
            )
            .await
            .expect_err("the program loops forever");
        assert!(err.to_string().contains("fuel"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "stopped by the commit's budget"
        );
    }

    fn wasm_post_action() -> serde_json::Value {
        let wasm = modality_wasm_runtime::program_that_posts("/notes/from-program.text", "pwned")
            .expect("fixture wasm");
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &wasm);
        serde_json::json!({
            "method": "post",
            "path": "/__programs__/gate.wasm",
            "value": b64
        })
    }

    fn bootstrap_with_program() -> serde_json::Value {
        let mut bootstrap = bootstrap_commit_json();
        bootstrap["body"]
            .as_array_mut()
            .unwrap()
            .push(wasm_post_action());
        bootstrap
    }

    fn invoke_commit(signed: bool) -> serde_json::Value {
        let mut head = serde_json::json!({ "parent": "bootstrap" });
        if signed {
            head["signatures"] = serde_json::json!({ "alice_key": "sig" });
        }
        serde_json::json!({
            "body": [{
                "method": "invoke",
                "path": "/__programs__/gate.wasm",
                "value": { "args": {} }
            }],
            "head": head
        })
    }

    #[tokio::test]
    async fn sequenced_apply_rejects_unsigned_invoke_that_emits_post() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap_with_program().to_string(),
            "batch-bootstrap",
        )
        .await;

        let err = processor
            .process_commit("c1", "inv-unsigned", &invoke_commit(false).to_string())
            .await
            .expect_err("unsigned invoke emitting POST must be rejected");
        assert!(
            err.to_string()
                .contains("missing +signed_by(/parties/alice.id)"),
            "unexpected error: {err}"
        );
        {
            let ds = datastore.lock().await;
            let posted = ds
                .get_data_by_key("/contracts/c1/notes/from-program.text")
                .await
                .unwrap();
            assert!(posted.is_none());
        }
    }

    #[tokio::test]
    async fn sequenced_apply_accepts_signed_invoke_and_posts_emitted_state() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap_with_program().to_string(),
            "batch-bootstrap",
        )
        .await;

        let changes = processor
            .process_commit("c1", "inv-signed", &invoke_commit(true).to_string())
            .await
            .unwrap();
        assert!(changes.iter().any(|change| matches!(
            change,
            StateChange::Posted { path, .. } if path == "/notes/from-program.text"
        )));
        {
            let ds = datastore.lock().await;
            let posted = ds
                .get_data_by_key("/contracts/c1/notes/from-program.text")
                .await
                .unwrap()
                .expect("emitted post must be applied");
            assert_eq!(String::from_utf8(posted).unwrap(), "pwned");
        }
    }

    #[tokio::test]
    async fn an_applied_invoke_keeps_its_expansion_for_later_commits() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "bootstrap",
            &bootstrap_with_program().to_string(),
            "batch-bootstrap",
        )
        .await;
        sequence_commit(
            &processor,
            &datastore,
            "c1",
            "inv-1",
            &invoke_commit(true).to_string(),
            "batch-1",
        )
        .await;

        let stored = {
            let ds = datastore.lock().await;
            ds.get_data_by_key(&expanded_key("c1", "inv-1"))
                .await
                .unwrap()
                .and_then(|bytes| decode_expanded(&bytes))
                .expect("the expansion is stored")
        };
        assert_eq!(stored.body.len(), 1);
        assert_eq!(stored.body[0].method, "post");
        assert_eq!(
            stored.body[0]
                .emitted_by
                .as_ref()
                .map(|e| e.program.as_str()),
            Some("/__programs__/gate.wasm")
        );
        assert_eq!(stored.head.parent.as_deref(), Some("bootstrap"));

        // The history read back is what expanding it again gives.
        let accepted = {
            let ds = datastore.lock().await;
            crate::sequenced_rules::load_sequenced_parent_chain(&ds, "c1", Some("inv-1"))
                .await
                .unwrap()
        };
        let from_store = processor
            .stored_expansions("c1", &accepted)
            .await
            .unwrap()
            .expect("every invoke has one");
        let files: Vec<CommitFile> = accepted.iter().map(|(_, f)| f.clone()).collect();
        let wasm = wasm_modules_from_commits(&files).unwrap();
        let mut engine = WasmInvokeEngine::new(DEFAULT_GAS_LIMIT);
        let again = expand_prefix("c1", &accepted, &wasm, Some(&mut engine))
            .unwrap()
            .0;
        let emitters = |commits: &[CommitFile]| -> Vec<Option<Emitter>> {
            commits
                .iter()
                .flat_map(|c| c.body.iter().map(|a| a.emitted_by.clone()))
                .collect()
        };
        assert_eq!(
            serde_json::to_value(&from_store).unwrap(),
            serde_json::to_value(&again).unwrap()
        );
        assert_eq!(emitters(&from_store), emitters(&again));

        let mut next = invoke_commit(true);
        next["head"]["parent"] = serde_json::json!("inv-1");
        processor
            .process_commit("c1", "inv-2", &next.to_string())
            .await
            .expect("a later invoke checks against the stored history");
    }

    async fn balance_of(
        datastore: &Arc<Mutex<DatastoreManager>>,
        asset_contract: &str,
        asset_id: &str,
        owner: &str,
    ) -> u64 {
        let ds = datastore.lock().await;
        let keys = [
            ("contract_id".to_string(), asset_contract.to_string()),
            ("asset_id".to_string(), asset_id.to_string()),
            ("owner_contract_id".to_string(), owner.to_string()),
        ]
        .into_iter()
        .collect();
        AssetBalance::find_one_multi(&ds, keys)
            .await
            .unwrap()
            .map(|b| b.balance)
            .unwrap_or(0)
    }

    fn create_drops_json() -> serde_json::Value {
        serde_json::json!({
            "body": [{
                "method": "create",
                "value": { "asset_id": "drops", "quantity": 100, "divisibility": 1 }
            }],
            "head": {}
        })
    }

    fn send_json(to: &str, amount: u64) -> serde_json::Value {
        serde_json::json!({
            "method": "send",
            "value": { "asset_id": "drops", "to_contract": to, "amount": amount }
        })
    }

    fn recv_json(send_commit_id: &str, send_index: Option<u64>) -> serde_json::Value {
        let mut value = serde_json::json!({ "send_commit_id": send_commit_id });
        if let Some(index) = send_index {
            value["send_index"] = serde_json::json!(index);
        }
        serde_json::json!({ "body": [{ "method": "recv", "value": value }], "head": {} })
    }

    #[tokio::test]
    async fn recv_takes_each_send_of_a_commit_by_index() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        let create = create_drops_json().to_string();
        sequence_commit(&processor, &datastore, "faucet", "create", &create, "b1").await;
        let split = serde_json::json!({
            "body": [send_json("bob", 4), send_json("bob", 6), send_json("carol", 1)],
            "head": { "parent": "create" }
        })
        .to_string();
        sequence_commit(&processor, &datastore, "faucet", "split", &split, "b2").await;
        assert_eq!(
            balance_of(&datastore, "faucet", "drops", "faucet").await,
            89
        );

        let recv = |id: &str, index| recv_json(id, index).to_string();
        processor
            .process_commit("bob", "r0", &recv("split", None))
            .await
            .expect("no index is the first SEND");
        processor
            .process_commit("bob", "r1", &recv("split", Some(1)))
            .await
            .expect("the second SEND is receivable too");
        assert_eq!(balance_of(&datastore, "faucet", "drops", "bob").await, 10);

        let again = processor
            .process_commit("bob", "r1-again", &recv("split", Some(1)))
            .await
            .expect_err("each SEND is received once");
        assert!(
            again
                .to_string()
                .contains("SEND 1 of commit split already received"),
            "unexpected error: {again}"
        );
        let first_again = processor
            .process_commit("bob", "r0-again", &recv("split", Some(0)))
            .await
            .expect_err("index 0 is the SEND a RECV without an index took");
        assert!(first_again.to_string().contains("already received"));
        let not_bob = processor
            .process_commit("bob", "r2", &recv("split", Some(2)))
            .await
            .expect_err("the third SEND is carol's");
        assert!(not_bob.to_string().contains("not the intended recipient"));
        let missing = processor
            .process_commit("bob", "r3", &recv("split", Some(3)))
            .await
            .expect_err("there is no fourth SEND");
        assert!(missing.to_string().contains("No SEND 3 of commit split"));
        processor
            .process_commit("carol", "rc", &recv("split", Some(2)))
            .await
            .expect("carol receives hers");
        assert_eq!(balance_of(&datastore, "faucet", "drops", "carol").await, 1);
    }

    fn held_send_json(creator: &str, to: &str, amount: u64) -> serde_json::Value {
        serde_json::json!({
            "method": "send",
            "value": { "asset_id": "drops", "asset_contract": creator, "to_contract": to, "amount": amount }
        })
    }

    fn one(action: serde_json::Value, parent: &str) -> String {
        serde_json::json!({ "body": [action], "head": { "parent": parent } }).to_string()
    }

    #[tokio::test]
    async fn a_received_asset_is_sent_on() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        let create = create_drops_json().to_string();
        sequence_commit(&processor, &datastore, "faucet", "create", &create, "b1").await;
        let to_bob = one(send_json("bob", 10), "create");
        sequence_commit(&processor, &datastore, "faucet", "to-bob", &to_bob, "b2").await;
        let recv = recv_json("to-bob", None).to_string();
        sequence_commit(&processor, &datastore, "bob", "bob-recv", &recv, "b3").await;

        let own = processor
            .process_commit("bob", "own", &one(send_json("carol", 4), "bob-recv"))
            .await
            .expect_err("bob created no drops");
        assert!(
            own.to_string()
                .contains("Asset drops not found in contract bob"),
            "{own}"
        );
        let self_named = processor
            .process_commit(
                "bob",
                "self",
                &one(held_send_json("bob", "carol", 4), "bob-recv"),
            )
            .await
            .expect_err("an own asset omits asset_contract");
        assert!(
            self_named.to_string().contains("must omit asset_contract"),
            "{self_named}"
        );
        let too_much = processor
            .process_commit(
                "bob",
                "much",
                &one(held_send_json("faucet", "carol", 11), "bob-recv"),
            )
            .await
            .expect_err("bob holds 10");
        assert!(
            too_much.to_string().contains("Insufficient balance"),
            "{too_much}"
        );

        let to_carol = one(held_send_json("faucet", "carol", 4), "bob-recv");
        sequence_commit(&processor, &datastore, "bob", "to-carol", &to_carol, "b4").await;
        assert_eq!(balance_of(&datastore, "faucet", "drops", "bob").await, 6);
        let recv = recv_json("to-carol", None).to_string();
        sequence_commit(&processor, &datastore, "carol", "carol-recv", &recv, "b5").await;
        assert_eq!(balance_of(&datastore, "faucet", "drops", "carol").await, 4);

        // Back to its creator: the faucet's own supply grows again.
        let home = one(held_send_json("faucet", "faucet", 4), "carol-recv");
        sequence_commit(&processor, &datastore, "carol", "home", &home, "b6").await;
        processor
            .process_commit(
                "faucet",
                "faucet-recv",
                &one(recv_json("home", None)["body"][0].clone(), "to-bob"),
            )
            .await
            .unwrap();
        assert_eq!(
            balance_of(&datastore, "faucet", "drops", "faucet").await,
            94
        );
        assert_eq!(balance_of(&datastore, "faucet", "drops", "carol").await, 0);
    }

    #[tokio::test]
    async fn a_recv_that_misstates_its_send_is_refused() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        let create = create_drops_json().to_string();
        sequence_commit(&processor, &datastore, "faucet", "create", &create, "b1").await;
        let mut send = send_json("pool", 4);
        send["value"]["memo"] = serde_json::json!({ "min_out": 3 });
        sequence_commit(
            &processor,
            &datastore,
            "faucet",
            "s",
            &one(send, "create"),
            "b2",
        )
        .await;

        let claim = |extra: serde_json::Value| {
            let mut value = serde_json::json!({ "send_commit_id": "s" });
            for (k, v) in extra.as_object().unwrap() {
                value[k] = v.clone();
            }
            serde_json::json!({ "body": [{ "method": "recv", "value": value }], "head": {} })
                .to_string()
        };
        for (extra, why, says) in [
            (
                serde_json::json!({ "amount": 5 }),
                "the amount",
                "has amount 4, not 5",
            ),
            (
                serde_json::json!({ "asset_contract": "faucet", "asset_id": "gold" }),
                "the asset",
                "has asset_id drops",
            ),
            (
                serde_json::json!({ "from_contract": "mallory" }),
                "the sender",
                "has from_contract faucet",
            ),
            (
                serde_json::json!({ "asset_id": "drops" }),
                "an own asset",
                "not one this contract created",
            ),
            (
                serde_json::json!({ "asset_contract": "other" }),
                "the creator",
                "has asset_contract faucet",
            ),
            (
                serde_json::json!({ "asset_contract": "pool" }),
                "the receiver as creator",
                "must omit asset_contract",
            ),
            (
                serde_json::json!({ "memo": { "min_out": 0 } }),
                "the memo",
                "has memo {\"min_out\":3}",
            ),
        ] {
            let err = processor
                .process_commit("pool", why, &claim(extra))
                .await
                .expect_err(why);
            assert!(err.to_string().contains(says), "{why}: {err}");
        }
        assert_eq!(balance_of(&datastore, "faucet", "drops", "pool").await, 0);
        processor
            .process_commit(
                "pool",
                "ok",
                &claim(serde_json::json!({
                    "from_contract": "faucet",
                    "asset_contract": "faucet",
                    "asset_id": "drops",
                    "amount": 4,
                    "memo": { "min_out": 3 }
                })),
            )
            .await
            .expect("every claim is true");
        assert_eq!(balance_of(&datastore, "faucet", "drops", "pool").await, 4);
    }

    #[tokio::test]
    async fn recv_takes_a_send_a_program_emitted() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        let wasm = modality_wasm_runtime::program_that_emits(&serde_json::json!([
            send_json("bob", 7),
            send_json("bob", 3)
        ]))
        .unwrap();
        let bootstrap = serde_json::json!({
            "body": [
                create_drops_json()["body"][0].clone(),
                {
                    "method": "post",
                    "path": "/__programs__/pay.wasm",
                    "value": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &wasm
                    )
                }
            ],
            "head": {}
        })
        .to_string();
        sequence_commit(&processor, &datastore, "treasury", "boot", &bootstrap, "b1").await;
        let invoke = serde_json::json!({
            "body": [{
                "method": "invoke",
                "path": "/__programs__/pay.wasm",
                "value": { "args": {} }
            }],
            "head": { "parent": "boot" }
        })
        .to_string();
        sequence_commit(&processor, &datastore, "treasury", "pay", &invoke, "b2").await;
        assert_eq!(
            balance_of(&datastore, "treasury", "drops", "treasury").await,
            90
        );

        processor
            .process_commit("bob", "r0", &recv_json("pay", None).to_string())
            .await
            .expect("a SEND the program emitted is receivable");
        processor
            .process_commit("bob", "r1", &recv_json("pay", Some(1)).to_string())
            .await
            .expect("so is its second");
        assert_eq!(balance_of(&datastore, "treasury", "drops", "bob").await, 10);
    }

    #[tokio::test]
    async fn a_commit_that_fails_part_way_writes_nothing() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = ContractProcessor::new(datastore.clone());
        let create = create_drops_json().to_string();
        sequence_commit(&processor, &datastore, "faucet", "create", &create, "b1").await;
        let overdraw = serde_json::json!({
            "body": [
                { "method": "post", "path": "/note.text", "value": "paid" },
                send_json("bob", 60),
                send_json("bob", 60)
            ],
            "head": { "parent": "create" }
        })
        .to_string();
        let err = processor
            .process_commit("faucet", "overdraw", &overdraw)
            .await
            .expect_err("the second SEND overdraws");
        assert!(err
            .to_string()
            .contains("Insufficient balance: have 40, need 60"));
        assert_eq!(
            balance_of(&datastore, "faucet", "drops", "faucet").await,
            100
        );
        let ds = datastore.lock().await;
        assert!(ds
            .get_data_by_key("/contracts/faucet/note.text")
            .await
            .unwrap()
            .is_none());
        assert!(SendRecord::find(&ds, "overdraw", 0)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_commit_retried_for_a_prefix_cert_is_debited_once() {
        let datastore = Arc::new(Mutex::new(DatastoreManager::create_in_memory().unwrap()));
        let processor = setup_mod_send(&datastore, true, &["peer1"]).await;
        let create = create_drops_json().to_string();
        sequence_commit(&processor, &datastore, "bob", "bob-create", &create, "b1").await;
        let send_and_recv = serde_json::json!({
            "body": [
                send_json("carol", 5),
                { "method": "recv", "value": { "send_commit_id": "send-mod" } }
            ],
            "head": { "parent": "bob-create" }
        })
        .to_string();
        for _ in 0..3 {
            let err = processor
                .process_commit("bob", "send-and-recv", &send_and_recv)
                .await
                .expect_err("no QC yet");
            assert!(err.to_string().contains("missing prefix_cert"));
        }
        assert_eq!(balance_of(&datastore, "bob", "drops", "bob").await, 100);

        {
            let ds = datastore.lock().await;
            let digest = crate::prefix_cert::build_prefix_from_store(&ds, "alice", "send-mod")
                .await
                .unwrap()
                .1;
            ds.save_prefix_cert(&serde_json::json!({
                "type": "prefix_cert",
                "source_contract": "alice",
                "through_commit": "send-mod",
                "prefix_digest": digest,
                "validator_peer_id": "peer1",
                "gas_used": 1,
                "fee_quoted": 0
            }))
            .unwrap();
        }
        processor
            .process_commit("bob", "send-and-recv", &send_and_recv)
            .await
            .expect("applies once the QC lands");
        assert_eq!(balance_of(&datastore, "bob", "drops", "bob").await, 95);
        assert_eq!(balance_of(&datastore, "alice", "MOD", "bob").await, 100);
    }
}
