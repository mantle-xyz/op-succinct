use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use alloy_provider::Provider;
use anyhow::{Context, Result};
use op_succinct_elfs::AGGREGATION_ELF;
use op_succinct_host_utils::{
    fetcher::OPSuccinctDataFetcher, get_agg_proof_stdin, host::OPSuccinctHost,
    metrics::MetricsGauge, witness_generation::WitnessGenerator,
};
use op_succinct_proof_utils::{
    cluster_submit_agg_proof, cluster_submit_range_proof, get_range_elf_embedded,
    ClusterProofConfig, ClusterProofHandle, ClusterProofHandleJson,
};
use sp1_sdk::{
    network::{proto::types::ExecutionStatus, FulfillmentStrategy},
    Elf, NetworkProver, ProveRequest, Prover, SP1ProofMode, SP1ProofWithPublicValues, SP1Stdin,
    SP1_CIRCUIT_VERSION,
};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::{
    db::DriverDBClient, record_proof_submit_duration, record_witnessgen_duration,
    OPSuccinctRequest, ProgramConfig, ProofBackend, RequestExecutionStatistics, RequestStatus,
    RequestType, StageOutcome, ValidityGauge,
};

pub struct OPSuccinctProofRequester<H: OPSuccinctHost> {
    pub host: Arc<H>,
    pub network_prover: Option<Arc<NetworkProver>>,
    pub fetcher: Arc<OPSuccinctDataFetcher>,
    pub db_client: Arc<DriverDBClient>,
    pub program_config: ProgramConfig,
    pub mock: bool,
    pub cluster: bool,
    pub cluster_config: Option<Arc<ClusterProofConfig>>,
    pub cluster_handles: Arc<Mutex<HashMap<i64, ClusterProofHandle>>>,
    pub range_strategy: FulfillmentStrategy,
    pub agg_strategy: FulfillmentStrategy,
    pub agg_mode: SP1ProofMode,
    pub safe_db_fallback: bool,
    pub max_price_per_pgu: u64,
    pub proving_timeout: u64,
    pub witnessgen_timeout: u64,
    pub range_cycle_limit: u64,
    pub range_gas_limit: u64,
    pub agg_cycle_limit: u64,
    pub agg_gas_limit: u64,
    pub whitelist: Option<Vec<Address>>,
    pub private_stdin: bool,
    pub min_auction_period: u64,
    pub auction_timeout: u64,
}

impl<H: OPSuccinctHost> OPSuccinctProofRequester<H> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: Arc<H>,
        network_prover: Option<Arc<NetworkProver>>,
        fetcher: Arc<OPSuccinctDataFetcher>,
        db_client: Arc<DriverDBClient>,
        program_config: ProgramConfig,
        mock: bool,
        cluster: bool,
        cluster_config: Option<Arc<ClusterProofConfig>>,
        cluster_handles: Arc<Mutex<HashMap<i64, ClusterProofHandle>>>,
        range_strategy: FulfillmentStrategy,
        agg_strategy: FulfillmentStrategy,
        agg_mode: SP1ProofMode,
        safe_db_fallback: bool,
        max_price_per_pgu: u64,
        proving_timeout: u64,
        witnessgen_timeout: u64,
        range_cycle_limit: u64,
        range_gas_limit: u64,
        agg_cycle_limit: u64,
        agg_gas_limit: u64,
        whitelist: Option<Vec<Address>>,
        private_stdin: bool,
        min_auction_period: u64,
        auction_timeout: u64,
    ) -> Result<Self> {
        anyhow::ensure!(
            !(mock && cluster),
            "mock and cluster modes are mutually exclusive — set only one of SP1_PROVER=cluster or mock=true"
        );
        anyhow::ensure!(
            !cluster || cluster_config.is_some(),
            "cluster mode requires cluster_config — ensure SP1_PROVER=cluster and artifact store are configured"
        );
        Ok(Self {
            host,
            network_prover,
            fetcher,
            db_client,
            program_config,
            mock,
            cluster,
            cluster_config,
            cluster_handles,
            range_strategy,
            agg_strategy,
            agg_mode,
            safe_db_fallback,
            max_price_per_pgu,
            proving_timeout,
            witnessgen_timeout,
            range_cycle_limit,
            range_gas_limit,
            agg_cycle_limit,
            agg_gas_limit,
            whitelist,
            private_stdin,
            min_auction_period,
            auction_timeout,
        })
    }

    /// Returns true if proofs are generated synchronously (mock mode only).
    /// Cluster mode now uses async submit-then-poll and enters the Prove state.
    pub fn is_synchronous_proving(&self) -> bool {
        self.mock
    }

    /// Submit a proof to the cluster, persist the handle, and store it in memory for polling.
    async fn submit_cluster_proof(
        &self,
        request: &OPSuccinctRequest,
        submit_result: Result<sp1_cluster_utils::ProofRequest>,
        error_gauge: ValidityGauge,
        label: &str,
    ) -> Result<()> {
        let proof_request = match submit_result {
            Ok(pr) => pr,
            Err(e) => {
                error_gauge.increment(1.0);
                return Err(e);
            }
        };

        let handle_json = ClusterProofHandleJson {
            proof_id: proof_request.proof_id.clone(),
            proof_output_id: proof_request.proof_output_id.clone().to_id(),
        };
        self.db_client.update_request_to_prove_cluster(request.id, &handle_json).await?;

        self.cluster_handles
            .lock()
            .await
            .insert(request.id, ClusterProofHandle { proof_request, consecutive_poll_failures: 0 });

        info!(
            request_id = request.id,
            start_block = request.start_block,
            end_block = request.end_block,
            "{label} submitted to cluster"
        );
        Ok(())
    }

    /// Generates the witness for a range proof.
    pub async fn range_proof_witnessgen(&self, request: &OPSuccinctRequest) -> Result<SP1Stdin> {
        let host_args = self
            .host
            .fetch(
                request.start_block as u64,
                request.end_block as u64,
                None,
                self.safe_db_fallback,
            )
            .await?;

        if let Some(l1_head) = self.host.get_l1_head_hash(&host_args) {
            let l1_head_block_number = self.fetcher.get_l1_header(l1_head.into()).await?.number;
            self.db_client.update_l1_head(request.id, l1_head_block_number as i64, l1_head).await?;
        }

        let witness = self.host.run(&host_args).await?;
        let sp1_stdin = self.host.witness_generator().get_sp1_stdin(witness)?;

        Ok(sp1_stdin)
    }

    /// Generates the witness for an aggregation proof.
    pub async fn agg_proof_witnessgen(
        &self,
        start_block: i64,
        end_block: i64,
        checkpointed_l1_block_hash: B256,
        l1_chain_id: i64,
        l2_chain_id: i64,
        prover_address: Address,
    ) -> Result<SP1Stdin> {
        // Recheck coverage because ranges can be invalidated after request selection.
        let range_proofs = self
            .db_client
            .get_complete_aggregation_range_proofs(
                start_block,
                end_block,
                &self.program_config.commitments,
                l1_chain_id,
                l2_chain_id,
            )
            .await?;

        // Deserialize the proofs and extract the boot infos and proofs.
        let mut boot_infos = Vec::with_capacity(range_proofs.len());
        let mut proofs = Vec::with_capacity(range_proofs.len());

        for proof in range_proofs.iter() {
            let proof_bytes = proof.proof.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Range proof for blocks {}-{} is missing proof data.",
                    proof.start_block,
                    proof.end_block,
                )
            })?;

            let mut proof_with_pv: SP1ProofWithPublicValues = bincode::deserialize(proof_bytes)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to deserialize range proof for blocks {}-{}: {e:?}",
                        proof.start_block,
                        proof.end_block,
                    )
                })?;

            boot_infos.push(proof_with_pv.public_values.read());
            proofs.push(proof_with_pv.proof.clone());
        }

        // This can fail for a few reasons:
        // 1. The L1 RPC is down (e.g. error code 32001). Double-check the L1 RPC is running
        //    correctly.
        // 2. The L1 head was re-orged and the block is no longer available. This is unlikely given
        //    we wait for 3 confirmations on a transaction.
        let headers = self
            .fetcher
            .get_header_preimages(&boot_infos, checkpointed_l1_block_hash)
            .await
            .context("Failed to get header preimages")?;

        // A range can be replaced between request selection and witness generation.
        // Check the heads committed by the proofs we are about to submit.
        let witnessed_heads: HashSet<_> = headers.iter().map(|header| header.hash_slow()).collect();
        for info in &boot_infos {
            anyhow::ensure!(
                witnessed_heads.contains(&info.l1Head),
                "Range L1 head {} is missing from the headers for checkpoint {checkpointed_l1_block_hash}",
                info.l1Head
            );
        }

        let stdin = get_agg_proof_stdin(
            proofs,
            boot_infos,
            headers,
            &self.program_config.range_vk,
            checkpointed_l1_block_hash,
            prover_address,
        )
        .context("Failed to get agg proof stdin")?;

        Ok(stdin)
    }

    /// Requests a range proof via the network prover.
    pub async fn request_range_proof(&self, stdin: SP1Stdin) -> Result<B256> {
        let network_prover = self
            .network_prover
            .as_ref()
            .context("network_prover required for request_range_proof")?;

        let proof_id = match network_prover
            .prove(&self.program_config.range_pk, stdin)
            .compressed()
            .strategy(self.range_strategy)
            .skip_simulation(true)
            .timeout(Duration::from_secs(self.proving_timeout))
            .min_auction_period(self.min_auction_period)
            .max_price_per_pgu(self.max_price_per_pgu)
            .cycle_limit(self.range_cycle_limit)
            .gas_limit(self.range_gas_limit)
            .private_stdin(self.private_stdin)
            .whitelist(self.whitelist.clone())
            .request()
            .await
        {
            Ok(proof_id) => proof_id,
            Err(e) => {
                ValidityGauge::RangeProofRequestErrorCount.increment(1.0);
                return Err(e);
            }
        };

        Ok(proof_id)
    }

    /// Requests an aggregation proof via the network prover.
    pub async fn request_agg_proof(&self, stdin: SP1Stdin) -> Result<B256> {
        let network_prover = self
            .network_prover
            .as_ref()
            .context("network_prover required for request_agg_proof")?;

        let proof_id = match network_prover
            .prove(&self.program_config.agg_pk, stdin)
            .mode(self.agg_mode)
            .strategy(self.agg_strategy)
            .timeout(Duration::from_secs(self.proving_timeout))
            .min_auction_period(self.min_auction_period)
            .max_price_per_pgu(self.max_price_per_pgu)
            .cycle_limit(self.agg_cycle_limit)
            .gas_limit(self.agg_gas_limit)
            .private_stdin(self.private_stdin)
            .whitelist(self.whitelist.clone())
            .request()
            .await
        {
            Ok(proof_id) => proof_id,
            Err(e) => {
                ValidityGauge::AggProofRequestErrorCount.increment(1.0);
                return Err(e);
            }
        };

        Ok(proof_id)
    }

    /// Generates a mock range proof and writes the execution statistics to the database.
    pub async fn generate_mock_range_proof(
        &self,
        request: &OPSuccinctRequest,
        stdin: SP1Stdin,
    ) -> Result<SP1ProofWithPublicValues> {
        let network_prover = self
            .network_prover
            .as_ref()
            .context("network_prover required for generate_mock_range_proof")?;

        info!(
            request_id = request.id,
            request_type = ?request.req_type,
            start_block = request.start_block,
            end_block = request.end_block,
            "Executing mock range proof"
        );

        let start_time = Instant::now();
        let (pv, report) = match network_prover
            .execute(Elf::Static(get_range_elf_embedded()), stdin)
            .calculate_gas(true)
            .deferred_proof_verification(false)
            .await
        {
            Ok((pv, report)) => (pv, report),
            Err(e) => {
                ValidityGauge::ExecutionErrorCount.increment(1.0);
                return Err(e.into());
            }
        };

        let execution_duration = start_time.elapsed().as_secs();

        info!(
            request_id = request.id,
            request_type = ?request.req_type,
            start_block = request.start_block,
            end_block = request.end_block,
            duration_s = execution_duration,
            "Executed mock range proof.",
        );

        let execution_statistics = RequestExecutionStatistics::new(report);

        self.db_client
            .insert_execution_statistics(
                request.id,
                serde_json::to_value(execution_statistics)?,
                execution_duration as i64,
            )
            .await?;

        Ok(SP1ProofWithPublicValues::create_mock_proof(
            &self.program_config.range_vk,
            pv,
            SP1ProofMode::Compressed,
            SP1_CIRCUIT_VERSION,
        ))
    }

    /// Generates a mock aggregation proof.
    pub async fn generate_mock_agg_proof(
        &self,
        request: &OPSuccinctRequest,
        stdin: SP1Stdin,
    ) -> Result<SP1ProofWithPublicValues> {
        let network_prover = self
            .network_prover
            .as_ref()
            .context("network_prover required for generate_mock_agg_proof")?;

        let start_time = Instant::now();
        let (pv, report) = match network_prover
            .execute(Elf::Static(AGGREGATION_ELF), stdin)
            .calculate_gas(true)
            .deferred_proof_verification(false)
            .await
        {
            Ok((pv, report)) => (pv, report),
            Err(e) => {
                ValidityGauge::ExecutionErrorCount.increment(1.0);
                return Err(e.into());
            }
        };

        let execution_duration = start_time.elapsed().as_secs();

        info!(
            request_id = request.id,
            request_type = ?request.req_type,
            start_block = request.start_block,
            end_block = request.end_block,
            duration_s = execution_duration,
            "Executed mock aggregation proof.",
        );

        let execution_statistics = RequestExecutionStatistics::new(report);

        self.db_client
            .insert_execution_statistics(
                request.id,
                serde_json::to_value(execution_statistics)?,
                execution_duration as i64,
            )
            .await?;

        Ok(SP1ProofWithPublicValues::create_mock_proof(
            &self.program_config.agg_vk,
            pv,
            self.agg_mode,
            SP1_CIRCUIT_VERSION,
        ))
    }

    /// Handles a failed proof request.
    ///
    /// If the request is a range proof and the number of failed requests is greater than 2 or the
    /// execution status is unexecutable, the request is split into two new requests. Otherwise,
    /// add_new_ranges will insert the new request. This ensures better failure-resilience. If the
    /// request to add two range requests fails, add_new_ranges will handle it gracefully by
    /// submitting the same range.
    #[tracing::instrument(
        name = "proof_requester.handle_failed_request",
        skip(self, request, execution_status)
    )]
    pub async fn handle_failed_request(
        &self,
        request: OPSuccinctRequest,
        execution_status: i32,
    ) -> Result<()> {
        if self.db_client.is_request_invalidated(request.id).await? {
            self.db_client.finish_invalidated_request(request.id).await?;
            info!(request_id = request.id, "Discarded invalidated proof request");
            return Ok(());
        }

        warn!(
            id = request.id,
            start_block = request.start_block,
            end_block = request.end_block,
            req_type = ?request.req_type,
            "Setting request to failed"
        );

        self.db_client.update_request_status(request.id, RequestStatus::Failed).await?;

        let l1_chain_id = self.fetcher.l1_provider.get_chain_id().await?;
        let l2_chain_id = self.fetcher.l2_provider.get_chain_id().await?;

        if request.end_block - request.start_block > 1 && request.req_type == RequestType::Range {
            let num_failed_requests = self
                .db_client
                .fetch_failed_request_count_by_block_range(
                    request.start_block,
                    request.end_block,
                    request.l1_chain_id,
                    request.l2_chain_id,
                    &self.program_config.commitments,
                )
                .await?;

            // NOTE: The failed_requests check here can be removed in V5.
            if num_failed_requests > 2 || execution_status == ExecutionStatus::Unexecutable as i32 {
                info!("Splitting failed request into two: {:?}", request.id);
                let mid_block = (request.start_block + request.end_block) / 2;
                let new_requests = vec![
                    OPSuccinctRequest::create_range_request(
                        request.mode,
                        request.start_block,
                        mid_block,
                        self.program_config.commitments.range_vkey_commitment,
                        self.program_config.commitments.rollup_config_hash,
                        l1_chain_id as i64,
                        l2_chain_id as i64,
                        self.fetcher.clone(),
                    )
                    .await?,
                    OPSuccinctRequest::create_range_request(
                        request.mode,
                        mid_block,
                        request.end_block,
                        self.program_config.commitments.range_vkey_commitment,
                        self.program_config.commitments.rollup_config_hash,
                        l1_chain_id as i64,
                        l2_chain_id as i64,
                        self.fetcher.clone(),
                    )
                    .await?,
                ];

                self.db_client.insert_requests(&new_requests).await?;
            }
        }

        Ok(())
    }

    #[tracing::instrument(name = "proof_requester.handle_cancelled_request", skip(self, request))]
    pub async fn handle_cancelled_request(&self, request: OPSuccinctRequest) -> Result<()> {
        warn!(
            id = request.id,
            start_block = request.start_block,
            end_block = request.end_block,
            req_type = ?request.req_type,
            "Setting request to cancelled"
        );

        self.db_client.update_request_status(request.id, RequestStatus::Cancelled).await?;

        Ok(())
    }

    /// Generates the stdin needed for a proof.
    pub(crate) async fn generate_proof_stdin(
        &self,
        request: &OPSuccinctRequest,
    ) -> Result<SP1Stdin> {
        let stdin = match request.req_type {
            RequestType::Range => self.range_proof_witnessgen(request).await?,
            RequestType::Aggregation => {
                self.agg_proof_witnessgen(
                    request.start_block,
                    request.end_block,
                    B256::from_slice(request.checkpointed_l1_block_hash.as_ref().ok_or_else(
                        || anyhow::anyhow!("Aggregation proof has no checkpointed block."),
                    )?),
                    request.l1_chain_id,
                    request.l2_chain_id,
                    Address::from_slice(request.prover_address.as_ref().ok_or_else(|| {
                        anyhow::anyhow!("Prover address must be set for aggregation proofs.")
                    })?),
                )
                .await?
            }
        };

        Ok(stdin)
    }

    /// Store a proof unless the request was invalidated while work was in flight.
    async fn store_completed_proof(&self, request_id: i64, proof: &[u8]) -> Result<()> {
        if self.db_client.update_proof_to_complete(request_id, proof).await? {
            return Ok(());
        }
        if self.db_client.finish_invalidated_request(request_id).await? {
            info!(request_id, "Discarded proof completed after invalidation");
            return Ok(());
        }
        anyhow::bail!("Request {request_id} could not transition to Complete")
    }

    /// Makes a proof request by updating statuses, generating witnesses, and then either requesting
    /// or mocking the proof depending on configuration.
    ///
    /// The caller tracks failures. Requests without capacity remain queued.
    #[tracing::instrument(name = "proof_requester.make_proof_request", skip(self, request))]
    pub async fn make_proof_request(
        &self,
        request: OPSuccinctRequest,
        max_witnesses: u64,
        max_proofs: u64,
    ) -> Result<()> {
        if !self
            .db_client
            .try_start_witness_generation(request.id, max_witnesses, max_proofs)
            .await?
        {
            info!(
                request_id = request.id,
                "Skipped request without capacity or valid queued state"
            );
            return Ok(());
        }

        info!(
            request_id = request.id,
            request_type = ?request.req_type,
            start_block = request.start_block,
            end_block = request.end_block,
            "Starting witness generation"
        );

        let witnessgen_started = Instant::now();
        // Generate the stdin needed for the proof, bounded by a wall-clock timeout. Host prefetch
        // can hang indefinitely when an L1/L2 node stops responding; without a timeout the spawned
        // task never finishes, so `handle_ongoing_tasks` never reaps it (it only processes
        // `is_finished()` handles) and the request pins a MAX_CONCURRENT_WITNESS_GEN slot forever.
        // On timeout we return an error so the task completes and the request is failed/retried.
        let stdin = match tokio::time::timeout(
            Duration::from_secs(self.witnessgen_timeout),
            self.generate_proof_stdin(&request),
        )
        .await
        {
            Ok(Ok(stdin)) => stdin,
            Ok(Err(e)) => {
                ValidityGauge::WitnessgenErrorCount.increment(1.0);
                record_witnessgen_duration(
                    request.req_type,
                    StageOutcome::Error,
                    witnessgen_started.elapsed(),
                );
                // A range that fails here is still in WitnessGeneration, so `handle_ongoing_tasks`
                // retries it whole rather than bisecting it (MANTLE_CHANGES.md §3.13).
                return Err(e);
            }
            Err(_) => {
                // Witnessgen hung (almost always an unresponsive L1/L2 node). We already know it
                // is a timeout right here, so handle it at the source: surface it (metric + warn)
                // and reset the request to Unrequested so it is retried AS THE SAME range. Do NOT
                // mark it Failed — that counts toward bisection and would fragment a range that is
                // fine. Returning Ok frees the concurrency slot without entering the failure path.
                ValidityGauge::WitnessgenTimeoutCount.increment(1.0);
                record_witnessgen_duration(
                    request.req_type,
                    StageOutcome::Timeout,
                    witnessgen_started.elapsed(),
                );
                warn!(
                    request_id = request.id,
                    request_type = ?request.req_type,
                    start_block = request.start_block,
                    end_block = request.end_block,
                    witnessgen_timeout = self.witnessgen_timeout,
                    "Witness generation timed out; resetting to Unrequested for retry (no bisection)"
                );
                // Do NOT use `?` here: if the reset write fails we must still return Ok so the task
                // completes cleanly. The request then stays in WitnessGeneration and the orphan
                // reaper (set_orphaned_tasks_to_failed) marks it Failed — not split now, though
                // that Failed row counts towards the >2 split threshold — and add_new_ranges
                // rebuilds the same range.
                // [MANTLE] Guarded (§3.13): only a row still Unrequested/WitnessGeneration and not
                // invalidated is reset. An invalidated row is left for the reaper to finish, and a
                // row another proposer already reaped and rebuilt is not revived as a second
                // request for the range.
                match self.db_client.reset_unaccepted_request_to_unrequested(request.id).await {
                    Ok(true) => {}
                    Ok(false) => info!(
                        request_id = request.id,
                        "Timed-out request already moved on (invalidated or reaped); left for the reaper"
                    ),
                    Err(reset_err) => warn!(
                        request_id = request.id,
                        error = ?reset_err,
                        "Failed to reset timed-out request to Unrequested; orphan reaper will mark it Failed and it will be rebuilt"
                    ),
                }
                return Ok(());
            }
        };
        let duration = witnessgen_started.elapsed();
        record_witnessgen_duration(request.req_type, StageOutcome::Ok, duration);

        self.db_client.update_witnessgen_duration(request.id, duration.as_secs() as i64).await?;

        info!(
            request_id = request.id,
            start_block = request.start_block,
            end_block = request.end_block,
            request_type = ?request.req_type,
            duration_s = duration.as_secs(),
            "Completed witness generation"
        );

        if self.db_client.is_request_invalidated(request.id).await? {
            self.db_client.finish_invalidated_request(request.id).await?;
            info!(request_id = request.id, "Discarded invalidated witness");
            return Ok(());
        }

        if self.mock {
            self.db_client.update_request_status(request.id, RequestStatus::Execution).await?;
        }

        match request.req_type {
            RequestType::Range => {
                if self.mock {
                    let proof = self.generate_mock_range_proof(&request, stdin).await?;
                    let proof_bytes = bincode::serialize(&proof)?;
                    self.store_completed_proof(request.id, &proof_bytes).await?;
                } else if self.cluster {
                    let cluster_config = self
                        .cluster_config
                        .as_ref()
                        .context("cluster_config required for cluster range proof")?;
                    let submit_started = Instant::now();
                    let result =
                        cluster_submit_range_proof(cluster_config, self.proving_timeout, stdin)
                            .await;
                    record_proof_submit_duration(
                        RequestType::Range,
                        ProofBackend::Cluster,
                        StageOutcome::of(&result),
                        submit_started.elapsed(),
                    );
                    // Box::pin erases the concrete Future type to break async type
                    // recursion that otherwise exceeds the default recursion_limit.
                    Box::pin(self.submit_cluster_proof(
                        &request,
                        result,
                        ValidityGauge::RangeProofRequestErrorCount,
                        "Range proof",
                    ))
                    .await?;
                } else {
                    let submit_started = Instant::now();
                    let result = self.request_range_proof(stdin).await;
                    record_proof_submit_duration(
                        RequestType::Range,
                        ProofBackend::Network,
                        StageOutcome::of(&result),
                        submit_started.elapsed(),
                    );
                    let proof_id = result?;
                    self.db_client.update_request_to_prove(request.id, proof_id).await?;

                    info!(
                        proof_id = request.id,
                        start_block = request.start_block,
                        end_block = request.end_block,
                        proof_request_time = ?request.created_at,
                        total_tx_fees = %request.total_tx_fees,
                        total_transactions = request.total_nb_transactions,
                        witnessgen_duration_s = request.witnessgen_duration,
                        total_eth_gas_used = request.total_eth_gas_used,
                        total_l1_fees = %request.total_l1_fees,
                        "Range proof request submitted to Succinct network"
                    );
                }
            }
            RequestType::Aggregation => {
                if self.mock {
                    let proof = self.generate_mock_agg_proof(&request, stdin).await?;
                    let proof_bytes = proof.bytes();
                    self.store_completed_proof(request.id, &proof_bytes).await?;
                } else if self.cluster {
                    let cluster_config = self
                        .cluster_config
                        .as_ref()
                        .context("cluster_config required for cluster agg proof")?;
                    let submit_started = Instant::now();
                    let result = cluster_submit_agg_proof(
                        cluster_config,
                        self.proving_timeout,
                        self.agg_mode,
                        stdin,
                    )
                    .await;
                    record_proof_submit_duration(
                        RequestType::Aggregation,
                        ProofBackend::Cluster,
                        StageOutcome::of(&result),
                        submit_started.elapsed(),
                    );
                    // Box::pin: see comment in Range branch above.
                    Box::pin(self.submit_cluster_proof(
                        &request,
                        result,
                        ValidityGauge::AggProofRequestErrorCount,
                        "Aggregation proof",
                    ))
                    .await?;
                } else {
                    let submit_started = Instant::now();
                    let result = self.request_agg_proof(stdin).await;
                    record_proof_submit_duration(
                        RequestType::Aggregation,
                        ProofBackend::Network,
                        StageOutcome::of(&result),
                        submit_started.elapsed(),
                    );
                    let proof_id = result?;
                    self.db_client.update_request_to_prove(request.id, proof_id).await?;

                    info!(
                        proof_id = request.id,
                        start_block = request.start_block,
                        end_block = request.end_block,
                        proof_request_time = ?request.created_at,
                        witnessgen_duration_s = request.witnessgen_duration,
                        checkpointed_l1_block_number = request.checkpointed_l1_block_number,
                        checkpointed_l1_block_hash = ?request.checkpointed_l1_block_hash,
                        "Aggregation proof request submitted to Succinct network"
                    );
                }
            }
        }

        Ok(())
    }
}
