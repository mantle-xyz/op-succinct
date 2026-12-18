#![recursion_limit = "256"]

use alloy_provider::{Provider, ProviderBuilder};
use anyhow::Result;
use op_succinct_host_utils::{
    fetcher::OPSuccinctDataFetcher,
    l1_selection::L1BlockSelectionConfig,
    metrics::{init_metrics_with_buckets, MetricsGauge},
    setup_logger,
};
use op_succinct_proof_utils::initialize_host;
use op_succinct_validity::{
    acquire_chain_lease, default_watchdog_threshold, read_proposer_env,
    spawn_chain_lease_heartbeat, spawn_progress_watchdog, DriverDBClient, LoopProgress, Proposer,
    RequesterConfig, ValidityGauge,
};
use std::sync::Arc;
use tikv_jemallocator::Jemalloc;
use tracing::info;

#[global_allocator]
static ALLOCATOR: Jemalloc = Jemalloc;

use clap::Parser;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to environment file
    #[arg(long, default_value = ".env")]
    env_file: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let provider = rustls::crypto::ring::default_provider();
    provider
        .install_default()
        .map_err(|e| anyhow::anyhow!("Failed to install default provider: {:?}", e))?;

    let args = Args::parse();

    dotenv::from_filename(args.env_file).ok();

    setup_logger();

    // Parse the L1 block selection config first so any user-facing error happens before
    // we touch RPCs or DBs. The SafeDB check (only needed for DA backends whose non-default
    // path goes through `optimism_safeHeadAtL1Block`) runs once the host is constructed.
    let l1_selection = L1BlockSelectionConfig::from_env()?;
    info!(
        tag = ?l1_selection.tag,
        confirmations = l1_selection.confirmations,
        is_default = l1_selection.is_default(),
        l1_head_buffer_override = ?l1_selection.head_buffer,
        "L1 block selection configured"
    );

    let fetcher =
        OPSuccinctDataFetcher::new_with_rollup_config_and_l1_selection(l1_selection).await?;

    // Read the environment variables.
    let env_config = read_proposer_env().await?;

    let db_client = Arc::new(DriverDBClient::new(&env_config.db_url).await?);

    let op_succinct_config_name_hash =
        alloy_primitives::keccak256(env_config.op_succinct_config_name.as_bytes());

    // Validate that at least one of gas_limit or range_proof_interval is nonzero
    if env_config.evm_gas_limit == 0 && env_config.range_proof_interval == 0 {
        return Err(anyhow::anyhow!(
            "At least one of GAS_LIMIT or RANGE_PROOF_INTERVAL must be non-zero"
        ));
    }

    // [MANTLE] The per-transaction weight only applies to gas-based splitting; set without a gas
    // limit it would be silently ignored, so refuse to start.
    if env_config.tx_gas_weight > 0 && env_config.evm_gas_limit == 0 {
        return Err(anyhow::anyhow!(
            "RANGE_PROOF_TX_GAS_WEIGHT is set but RANGE_PROOF_EVM_GAS_LIMIT is 0; the weight only \
             applies to gas-based range splitting. Set RANGE_PROOF_EVM_GAS_LIMIT or unset the weight"
        ));
    }

    let proposer_config = RequesterConfig {
        l1_chain_id: fetcher.l1_provider.get_chain_id().await? as i64,
        l2_chain_id: fetcher.l2_provider.get_chain_id().await? as i64,
        l2oo_address: env_config.l2oo_address,
        dgf_address: env_config.dgf_address,
        evm_gas_limit: env_config.evm_gas_limit,
        tx_gas_weight: env_config.tx_gas_weight,
        range_proof_interval: env_config.range_proof_interval,
        max_concurrent_witness_gen: env_config.max_concurrent_witness_gen,
        max_concurrent_proof_requests: env_config.max_concurrent_proof_requests,
        range_proof_strategy: env_config.range_proof_strategy,
        agg_proof_strategy: env_config.agg_proof_strategy,
        agg_proof_mode: env_config.agg_proof_mode,
        submission_interval: env_config.submission_interval,
        mock: env_config.mock,
        safe_db_fallback: env_config.safe_db_fallback,
        op_succinct_config_name_hash,
        use_kms_requester: env_config.use_kms_requester,
        max_price_per_pgu: env_config.max_price_per_pgu,
        proving_timeout: env_config.proving_timeout,
        witnessgen_timeout: env_config.witnessgen_timeout,
        network_calls_timeout: env_config.network_calls_timeout,
        range_cycle_limit: env_config.range_cycle_limit,
        range_gas_limit: env_config.range_gas_limit,
        agg_cycle_limit: env_config.agg_cycle_limit,
        agg_gas_limit: env_config.agg_gas_limit,
        whitelist: env_config.whitelist,
        private_stdin: env_config.private_stdin,
        min_auction_period: env_config.min_auction_period,
        auction_timeout: env_config.auction_timeout,
        tx_confirmation_timeout: env_config.tx_confirmation_timeout,
    };
    proposer_config.log();

    let l1_provider = ProviderBuilder::new().connect_http(env_config.l1_rpc.clone());

    let host = initialize_host(fetcher.clone().into());

    fetcher.validate_l1_selection().await?;

    // Initialize the metrics exporter before taking the chain lock, so a proposer waiting for
    // another one's lease is observable (`succinct_chain_lock_held` = 0).
    info!("Initializing metrics on port {}", env_config.metrics_port);
    init_metrics_with_buckets(&env_config.metrics_port, op_succinct_validity::HISTOGRAM_BUCKETS);
    // [MANTLE] Describe after the recorder is installed: before it, `describe_*` goes to the
    // no-op recorder and the HELP/unit lines are lost.
    ValidityGauge::register_all();
    op_succinct_validity::describe_histograms();

    // [MANTLE] Take the chain lock lease (waits while another live proposer holds it), keep it
    // renewed from a background heartbeat, and arm the main-loop progress watchdog. See
    // chain_lock.rs / MANTLE_CHANGES.md §3.10d.
    let chain_lease = acquire_chain_lease(
        db_client.as_ref(),
        proposer_config.l1_chain_id,
        proposer_config.l2_chain_id,
    )
    .await;
    spawn_chain_lease_heartbeat(db_client.clone(), chain_lease.clone());

    let progress = LoopProgress::new();
    let watchdog_threshold = match env_config.progress_watchdog_secs {
        Some(0) => None,
        Some(secs) => Some(std::time::Duration::from_secs(secs)),
        None => Some(default_watchdog_threshold(
            env_config.loop_interval,
            op_succinct_signer_utils::GasPolicy::from_env()
                .worst_case_send_secs(proposer_config.tx_confirmation_timeout),
        )),
    };
    match watchdog_threshold {
        Some(threshold) => {
            spawn_progress_watchdog(progress.clone(), chain_lease.clone(), threshold);
        }
        None => tracing::warn!("PROGRESS_WATCHDOG_SECS=0: main-loop progress watchdog disabled"),
    }

    let proposer = Arc::new(
        Proposer::new(
            l1_provider,
            db_client.clone(),
            fetcher.into(),
            proposer_config,
            env_config.signer,
            env_config.loop_interval,
            host,
            chain_lease.clone(),
            progress,
        )
        .await?,
    );

    // Spawn a thread for the proposer. [MANTLE] `initialize` (startup cleanup) runs inside the
    // task, under the chain lock and the `select!` below, so a lease lost during it also ends
    // the process — as when `run` did both.
    info!("Starting proposer.");
    let proposer_handle = tokio::spawn(async move {
        let result = match proposer.initialize().await {
            Ok(()) => proposer.run().await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::error!("Proposer error: {}", e);
            return Err(e);
        }
        Ok(())
    });

    // Run until the proposer task ends or the chain lock is lost. Losing the lock (lease lapsed,
    // taken over, or the progress watchdog fired) ends the process: returning from `main` drops
    // the runtime and with it every task, so no further L1 transaction is sent. The supervisor
    // restarts the process, which then waits to re-acquire the lock.
    tokio::select! {
        joined = proposer_handle => {
            if let Err(e) = joined? {
                tracing::error!("Proposer task failed: {}", e);
                return Err(e);
            }
        }
        reason = chain_lease.lost() => {
            tracing::error!(%reason, "Chain lock lost; exiting");
            return Err(anyhow::anyhow!("chain lock lost: {reason}"));
        }
    }

    Ok(())
}
