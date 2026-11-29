//! # Reconciliation Logic
//!
//! Main reconciliation loop for SecretManagerConfig resources.

mod artifact_path;
mod finalize;
mod provider;
mod sync;

pub use artifact_path::{ArtifactPathResult, resolve_artifact_path};
pub use finalize::finalize_reconciliation;
pub use provider::create_provider;
pub use sync::{SyncResult, sync_secrets};

use crate::config::SharedControllerConfig;
use crate::controller::reconciler::status::{update_status, update_status_phase};
use crate::controller::reconciler::types::{Reconciler, ReconcilerError, TriggerSource};
use crate::controller::reconciler::validation::{
    validate_duration_interval, validate_secret_manager_config,
};
use crate::crd::{ProviderConfig, SecretManagerConfig};
use crate::observability;
use kube_runtime::controller::Action;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, error, info, warn};

/// Main reconciliation function
/// Reconcile internal logic - errors are handled by error_policy() in main.rs
/// This separation prevents blocking watch/timer paths when many resources fail
/// Backoff logic is now in error_policy() layer as recommended by kube-rs best practices
pub async fn reconcile(
    config: Arc<SecretManagerConfig>,
    ctx: Arc<Reconciler>,
    trigger_source: TriggerSource,
    controller_config: SharedControllerConfig,
) -> Result<Action, ReconcilerError> {
    // A resource being deleted is finalized, never synced (startup reconciles call this
    // directly, without the watch loop's own check).
    if crate::controller::reconciler::deletion::is_deleting(&config) {
        return crate::controller::reconciler::deletion::finalize_deletion(&config, &ctx).await;
    }
    let start = Instant::now();
    let name = config.metadata.name.as_deref().unwrap_or("unknown");

    // Log trigger source at start of reconciliation
    debug!(
        "🔄 Reconciling SecretManagerConfig: {} (trigger source: {})",
        name,
        trigger_source.as_str()
    );

    // Create OpenTelemetry span for this reconciliation
    // This provides distributed tracing when Datadog/OTel is configured
    // The span will automatically be exported to Datadog if configured
    let provider_type = match &config.spec.provider {
        ProviderConfig::Gcp(_) => "gcp",
        ProviderConfig::Aws(_) => "aws",
        ProviderConfig::Azure(_) => "azure",
        ProviderConfig::OpenBao(_) => "openbao",
    };
    let span = tracing::span!(
        tracing::Level::INFO,
        "reconcile",
        resource.name = name,
        resource.namespace = config.metadata.namespace.as_deref().unwrap_or("default"),
        resource.kind = "SecretManagerConfig",
        resource.provider = provider_type
    );
    let _guard = span.enter();

    // Comprehensive validation of all CRD fields
    if let Err(e) = validate_secret_manager_config(&config) {
        error!("Validation error for {}: {}", name, e);
        // Update status to Failed with validation error
        let _ = update_status_phase(
            &ctx,
            &config,
            "Failed",
            Some(&format!("Validation failed: {e}")),
        )
        .await;
        return Err(ReconcilerError::ReconciliationFailed(e));
    }

    // Validate GitRepository pull interval - must be at least configured minimum to avoid rate limits
    let min_git_pull_interval = {
        let cfg = controller_config.read().await;
        cfg.min_gitrepository_pull_interval_secs
    };
    if let Err(e) = validate_duration_interval(
        &config.spec.git_repository_pull_interval,
        "gitRepositoryPullInterval",
        min_git_pull_interval,
    ) {
        let err = anyhow::anyhow!(
            "Invalid gitRepositoryPullInterval '{}': {}",
            config.spec.git_repository_pull_interval,
            e
        );
        error!("Validation error for {}: {}", name, err);
        // Update status to Failed with validation error
        let _ = update_status_phase(
            &ctx,
            &config,
            "Failed",
            Some(&format!("Invalid gitRepositoryPullInterval: {e}")),
        )
        .await;
        return Err(ReconcilerError::ReconciliationFailed(err));
    }

    // Validate reconcile interval - must be at least configured minimum to avoid rate limits
    let min_reconcile_interval = {
        let cfg = controller_config.read().await;
        cfg.min_reconcile_interval_secs
    };
    if let Err(e) = validate_duration_interval(
        &config.spec.reconcile_interval,
        "reconcileInterval",
        min_reconcile_interval,
    ) {
        let err = anyhow::anyhow!(
            "Invalid reconcileInterval '{}': {}",
            config.spec.reconcile_interval,
            e
        );
        error!("Validation error for {}: {}", name, err);
        // Update status to Failed with validation error
        let _ = update_status_phase(
            &ctx,
            &config,
            "Failed",
            Some(&format!("Invalid reconcileInterval: {e}")),
        )
        .await;
        return Err(ReconcilerError::ReconciliationFailed(err));
    }

    // Check if reconciliation is suspended
    // Suspended resources skip reconciliation entirely, even for manual triggers
    // This is useful for troubleshooting or during intricate CI/CD transitions
    if config.spec.suspend {
        info!(
            "Reconciliation suspended for SecretManagerConfig: {} - skipping reconciliation",
            name
        );
        // Update status to indicate suspended state
        if let Err(e) = update_status_phase(
            &ctx,
            &config,
            "Suspended",
            Some("Reconciliation is suspended - no secrets will be synced"),
        )
        .await
        {
            warn!("Failed to update status to Suspended: {}", e);
        }
        // Return Action::await_change() to wait for suspend to be cleared
        // This ensures we don't reconcile until suspend is set to false
        return Ok(Action::await_change());
    }

    // Check if this is a manual reconciliation trigger (via annotation)
    let is_manual_trigger = config
        .metadata
        .annotations
        .as_ref()
        .and_then(|ann| ann.get("secret-management.octopilot.io/reconcile"))
        .is_some();

    // The annotation is a one-shot request: consume it now. Left in place until a
    // successful sync, a failing resource would be reconciled again by every status
    // update it writes, in a tight loop.
    if is_manual_trigger {
        if let Err(e) =
            crate::controller::reconciler::status::clear_manual_trigger_annotation(&ctx, &config)
                .await
        {
            warn!("Failed to clear manual trigger annotation: {}", e);
        }
    }

    // Determine trigger source for logging
    let trigger_source_str = if is_manual_trigger {
        "manual-cli"
    } else {
        // Check if this was triggered by an event or timer
        // Since we can't easily distinguish between event-based and timer-based here,
        // we'll log based on whether there's an existing backoff state
        let resource_key = format!(
            "{}/{}",
            config.metadata.namespace.as_deref().unwrap_or("default"),
            name
        );
        let has_errors = ctx
            .backoff_states
            .lock()
            .ok()
            .and_then(|states| states.get(&resource_key).map(|s| s.error_count > 0))
            .unwrap_or(false);

        if has_errors {
            "retry-after-error"
        } else {
            "timer-or-event"
        }
    };

    debug!(
        "🔄 Reconciling SecretManagerConfig: {} (trigger source: {})",
        name, trigger_source_str
    );

    observability::metrics::increment_reconciliations();

    // Update status to Started
    if let Err(e) =
        update_status_phase(&ctx, &config, "Started", Some("Reconciliation started")).await
    {
        warn!("Failed to update status to Started: {}", e);
    }

    // Set up notifications if configured
    // Note: FluxCD and ArgoCD notifications are configured independently:
    // - FluxCD shops only need fluxcd.providerRef (for GitRepository sources)
    // - ArgoCD shops only need argocd (for Application sources)
    // - Both can be configured if using both GitOps tools
    if let Some(notifications) = &config.spec.notifications {
        // FluxCD: Ensure Alert CRD exists for GitRepository sources
        // Only set up if fluxcd.providerRef is configured AND source is GitRepository
        if let Some(fluxcd_config) = &notifications.fluxcd {
            if config.spec.source_ref.kind == "GitRepository" {
                if let Err(e) = crate::controller::reconciler::notifications::ensure_fluxcd_alert(
                    &ctx,
                    &config,
                    &fluxcd_config.provider_ref,
                )
                .await
                {
                    warn!("Failed to set up FluxCD notification alert: {}", e);
                    // Don't fail reconciliation if notification setup fails
                }
            } else {
                // fluxcd configured but source is not GitRepository - skip silently
                // This allows users to have the same config template for both GitOps tools
                debug!(
                    "Skipping FluxCD notification setup - fluxcd configured but source is {} (not GitRepository)",
                    config.spec.source_ref.kind
                );
            }
        }

        // ArgoCD: Add annotations to Application resource
        // Only set up if argocd is configured AND source is Application
        if let Some(argocd_config) = &notifications.argocd {
            if config.spec.source_ref.kind == "Application" {
                if let Err(e) =
                    crate::controller::reconciler::notifications::send_argocd_notification(
                        &ctx,
                        &config.spec.source_ref,
                        &argocd_config.subscriptions,
                    )
                    .await
                {
                    warn!("Failed to set up ArgoCD notification annotations: {}", e);
                    // Don't fail reconciliation if notification setup fails
                }
            } else {
                // argocd configured but source is not Application - skip silently
                // This allows users to have the same config template for both GitOps tools
                debug!(
                    "Skipping ArgoCD notification setup - argocd configured but source is {} (not Application)",
                    config.spec.source_ref.kind
                );
            }
        }
    }

    // Validate and log SecretManagerConfig resource first
    debug!(
        "Reconciling SecretManagerConfig: {} in namespace: {}",
        name,
        config.metadata.namespace.as_deref().unwrap_or("default")
    );

    // Resolve artifact path
    let artifact_path = match resolve_artifact_path(&config, &ctx).await {
        Ok(ArtifactPathResult::Path(path)) => path,
        Ok(ArtifactPathResult::AwaitChange) => {
            // The source is not there yet. await_change() would wait for a change to this
            // resource, which never comes: check again later (the GitRepository watch
            // also triggers as soon as it appears).
            let delay = std::time::Duration::from_secs(60);
            crate::controller::reconciler::retry::schedule(
                config.metadata.namespace.as_deref().unwrap_or("default"),
                name,
                delay,
            );
            return Ok(Action::requeue(delay));
        }
        Ok(ArtifactPathResult::Error(e)) => return Err(e),
        Err(e) => return Err(e),
    };

    // Create provider client
    let provider = create_provider(&config, &ctx).await?;

    // Determine sync mode: secrets vs configs (properties)
    // Configs are stored in config stores (Parameter Store, App Configuration)
    // Secrets are stored in secret stores (Secret Manager, Key Vault)
    let is_configs_enabled = config
        .spec
        .configs
        .as_ref()
        .map(|c| c.enabled)
        .unwrap_or(false);

    // Generate status description based on what we're syncing
    // This helps users understand what the controller is doing
    let description = if is_configs_enabled {
        // Syncing to config stores (non-secret configuration values)
        match &config.spec.provider {
            ProviderConfig::Gcp(_) => "Reconciling properties to Parameter Manager",
            ProviderConfig::Aws(_) => "Reconciling properties to Parameter Store",
            ProviderConfig::Azure(_) => "Reconciling properties to App Configuration",
            ProviderConfig::OpenBao(_) => "Reconciling properties to OpenBao",
        }
    } else {
        // Syncing to secret stores (sensitive values)
        match &config.spec.provider {
            ProviderConfig::Gcp(_) => "Reconciling secrets to Secret Manager",
            ProviderConfig::Aws(_) => "Reconciling secrets to Secrets Manager",
            ProviderConfig::Azure(_) => "Reconciling secrets to Key Vault",
            ProviderConfig::OpenBao(_) => "Reconciling secrets to OpenBao",
        }
    };

    // Update status to Updating - indicates we're actively syncing secrets/configs
    if let Err(e) = update_status_phase(&ctx, &config, "Updating", Some(description)).await {
        warn!("Failed to update status to Updating: {}", e);
    }

    // Sync secrets
    let (sync_result, synced_secrets, synced_properties): (
        Result<u32, ReconcilerError>,
        std::collections::HashMap<String, crate::crd::ResourceSyncState>,
        std::collections::HashMap<String, crate::crd::ResourceSyncState>,
    ) = match sync_secrets(&config, &ctx, &*provider, &artifact_path).await {
        Ok((SyncResult::Success(count), synced_secrets, synced_properties)) => {
            (Ok(count), synced_secrets, synced_properties)
        }
        Ok((SyncResult::TransientError, synced_secrets, synced_properties)) => {
            // Transient error - retry after delay, but preserve synced_secrets and synced_properties state
            // Update status with current state before retrying
            let current_count = config
                .status
                .as_ref()
                .and_then(|s| s.secrets_synced)
                .unwrap_or(0);
            let _ = update_status(
                &ctx,
                &config,
                current_count,
                &synced_secrets,
                &synced_properties,
            )
            .await;
            // Retry sooner than the interval, backing off while the error persists.
            let namespace = config.metadata.namespace.as_deref().unwrap_or("default");
            let attempt = ctx.backoff_states.lock().map_or(1, |mut states| {
                let state = states.entry(format!("{namespace}/{name}")).or_default();
                state.increment_error();
                state.error_count
            });
            let delay = crate::controller::reconciler::retry::transient_delay(attempt);
            warn!(
                "Transient error syncing {}: retrying in {}s (attempt {})",
                name,
                delay.as_secs(),
                attempt
            );
            crate::controller::reconciler::retry::schedule(namespace, name, delay);
            return Ok(Action::requeue(delay));
        }
        Ok((SyncResult::Error(e), synced_secrets, synced_properties)) => {
            // What this run wrote before failing is recorded all the same: unrecorded,
            // it could never be pruned or deleted with the resource.
            if let Err(record_err) = crate::controller::reconciler::deletion::record_sync_state(
                &ctx,
                &config,
                &synced_secrets,
                &synced_properties,
            )
            .await
            {
                warn!("{}", record_err);
            }
            // update_status writes Ready; a failed sync is reported as Failed.
            let _ = update_status_phase(&ctx, &config, "Failed", Some(&e.to_string())).await;
            return Err(e);
        }
        Err(e) => return Err(e),
    };

    let secrets_synced = sync_result?;

    // Finalize reconciliation (includes status update with synced_secrets and synced_properties)
    finalize_reconciliation(
        &config,
        &ctx,
        start,
        secrets_synced,
        is_manual_trigger,
        &synced_secrets,
        &synced_properties,
    )
    .await
}
