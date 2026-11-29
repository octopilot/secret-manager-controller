//! # Deletion policy
//!
//! Deleting a SecretManagerConfig leaves every secret it synced in the provider unless
//! it asks otherwise. With the annotation
//! `secret-management.octopilot.io/deletion-policy: "Delete"`, the controller puts a
//! finalizer on the resource, and when the resource is deleted it first deletes from
//! the provider every secret the resource's own status records as existing, then
//! removes the finalizer.
//!
//! As with pruning, nothing is found by listing the provider: only what this resource
//! recorded is deleted, so a secret it never wrote is never touched, whatever its name.
//! The source (Git) is not needed, so a config whose repository or path is gone can
//! still be cleaned up.
//!
//! Removing the annotation removes the finalizer, so a resource is never stuck: the
//! policy can be changed back to orphaning at any point, deletion included.

use crate::controller::reconciler::processing::prune::is_not_found;
use crate::controller::reconciler::reconcile::create_provider;
use crate::controller::reconciler::status::update_status_phase;
use crate::controller::reconciler::types::{Reconciler, ReconcilerError};
use crate::crd::{ResourceSyncState, SecretManagerConfig};
use crate::provider::SecretManagerProvider;
use anyhow::Context;
use kube::api::{Patch, PatchParams};
use kube_runtime::controller::Action;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{error, info, warn};

/// Annotation that chooses what happens to synced secrets when the resource is deleted.
/// `"Delete"` deletes them; anything else (or no annotation) leaves them.
pub const DELETION_POLICY_ANNOTATION: &str = "secret-management.octopilot.io/deletion-policy";

/// Finalizer held while the deletion policy is `Delete`.
pub const FINALIZER: &str = "secret-management.octopilot.io/cleanup";

/// Whether `config` asks for its secrets to be deleted with it.
#[must_use]
pub fn deletes_secrets(config: &SecretManagerConfig) -> bool {
    config
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(DELETION_POLICY_ANNOTATION))
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("delete"))
}

/// Whether `config` carries this controller's finalizer.
#[must_use]
pub fn has_finalizer(config: &SecretManagerConfig) -> bool {
    config
        .metadata
        .finalizers
        .as_ref()
        .is_some_and(|finalizers| finalizers.iter().any(|f| f == FINALIZER))
}

/// Whether `config` is being deleted.
#[must_use]
pub fn is_deleting(config: &SecretManagerConfig) -> bool {
    config.metadata.deletion_timestamp.is_some()
}

/// The secrets the status records as existing in the provider, sorted by name.
#[must_use]
pub fn recorded_secrets(config: &SecretManagerConfig) -> Vec<String> {
    let mut names: Vec<String> = config
        .status
        .as_ref()
        .and_then(|status| status.sync.as_ref())
        .and_then(|sync| sync.secrets.as_ref())
        .map(|secrets| {
            secrets
                .iter()
                .filter(|(_, state)| state.exists)
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default();
    names.sort_unstable();
    names
}

/// The finalizer list `config` should have: `wanted` adds ours, otherwise it is removed.
/// `None` when the list is already right.
#[must_use]
pub fn finalizers_after(config: &SecretManagerConfig, wanted: bool) -> Option<Vec<String>> {
    let current = config.metadata.finalizers.clone().unwrap_or_default();
    let present = current.iter().any(|f| f == FINALIZER);
    match (wanted, present) {
        (true, false) => {
            let mut next = current;
            next.push(FINALIZER.to_string());
            Some(next)
        }
        (false, true) => Some(current.into_iter().filter(|f| f != FINALIZER).collect()),
        _ => None,
    }
}

/// Add or remove the finalizer so it matches `wanted`. Returns whether it patched.
///
/// The patch carries the resourceVersion it was computed from, so a concurrent change
/// to the finalizer list (another controller's) fails it rather than being overwritten;
/// the next reconcile retries.
pub async fn set_finalizer(
    ctx: &Reconciler,
    config: &SecretManagerConfig,
    wanted: bool,
) -> anyhow::Result<bool> {
    let Some(finalizers) = finalizers_after(config, wanted) else {
        return Ok(false);
    };
    let name = config.metadata.name.as_deref().unwrap_or("unknown");
    let namespace = config.metadata.namespace.as_deref().unwrap_or("default");
    let api: kube::Api<SecretManagerConfig> = kube::Api::namespaced(ctx.client.clone(), namespace);
    let patch = serde_json::json!({
        "metadata": {
            "resourceVersion": config.metadata.resource_version,
            "finalizers": finalizers,
        }
    });
    match api
        .patch(name, &PatchParams::default(), &Patch::Merge(patch))
        .await
    {
        Ok(_) => Ok(true),
        // Gone already: nothing left to hold.
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(false),
        Err(e) => Err(e).with_context(|| {
            format!(
                "Failed to {} finalizer on SecretManagerConfig {namespace}/{name}",
                if wanted { "add the" } else { "remove the" }
            )
        }),
    }
}

/// Delete `names` from the provider. Not-found counts as deleted. Returns how many were
/// deleted (or already gone) and the failures.
pub async fn delete_recorded(
    provider: &dyn SecretManagerProvider,
    names: &[String],
) -> (u32, Vec<String>) {
    let mut deleted = 0;
    let mut failures = Vec::new();
    for name in names {
        match provider.delete_secret(name).await {
            Ok(()) => {
                deleted += 1;
                info!(
                    "🗑️  Deleted secret '{}' (its SecretManagerConfig was deleted)",
                    name
                );
            }
            Err(e) if is_not_found(&e) => {
                deleted += 1;
                info!("Secret '{}' is already gone from the provider", name);
            }
            Err(e) => {
                error!("Failed to delete secret {}: {}", name, e);
                failures.push(format!("{name}: {e}"));
            }
        }
    }
    (deleted, failures)
}

/// Handle a resource that is being deleted. Called before anything else in a reconcile,
/// suspended or not: a deletion is an explicit request, and holding it hostage to
/// `suspend` would leave the resource stuck.
pub async fn finalize_deletion(
    config: &Arc<SecretManagerConfig>,
    ctx: &Arc<Reconciler>,
) -> Result<Action, ReconcilerError> {
    let name = config.metadata.name.as_deref().unwrap_or("unknown");
    if !has_finalizer(config) {
        return Ok(Action::await_change());
    }
    if !deletes_secrets(config) {
        info!(
            "SecretManagerConfig {} deleted: leaving its secrets (no Delete policy)",
            name
        );
        set_finalizer(ctx, config, false).await?;
        return Ok(Action::await_change());
    }

    let names = recorded_secrets(config);
    if !names.is_empty() {
        let provider = create_provider(config, ctx).await?;
        let (deleted, failures) = delete_recorded(&*provider, &names).await;
        if !failures.is_empty() {
            let message = format!(
                "Deleting: {} of {} secret(s) could not be deleted: {}",
                failures.len(),
                names.len(),
                failures.join("; ")
            );
            warn!("SecretManagerConfig {}: {}", name, message);
            let _ = update_status_phase(ctx, config, "Deleting", Some(&message)).await;
            // The finalizer stays; error_policy retries with backoff.
            return Err(ReconcilerError::ReconciliationFailed(anyhow::anyhow!(
                message
            )));
        }
        info!(
            "SecretManagerConfig {} deleted: deleted its {} secret(s)",
            name, deleted
        );
    }
    set_finalizer(ctx, config, false).await?;
    Ok(Action::await_change())
}

/// Merge `synced` into what the status already records, so a failed sync still records
/// the secrets it created before failing (they could otherwise never be pruned or
/// cleaned up). Entries already recorded are kept; new ones are added.
#[must_use]
pub fn merged_with_recorded(
    recorded: Option<&HashMap<String, ResourceSyncState>>,
    synced: &HashMap<String, ResourceSyncState>,
) -> HashMap<String, ResourceSyncState> {
    let mut merged = recorded.cloned().unwrap_or_default();
    for (name, state) in synced {
        merged.insert(name.clone(), state.clone());
    }
    merged
}

/// Record in the status the secrets and properties a failed sync wrote, without
/// touching phase or conditions (the caller reports the failure).
pub async fn record_sync_state(
    ctx: &Reconciler,
    config: &SecretManagerConfig,
    synced_secrets: &HashMap<String, ResourceSyncState>,
    synced_properties: &HashMap<String, ResourceSyncState>,
) -> anyhow::Result<()> {
    if synced_secrets.is_empty() && synced_properties.is_empty() {
        return Ok(());
    }
    let recorded = config
        .status
        .as_ref()
        .and_then(|status| status.sync.as_ref());
    let secrets = merged_with_recorded(recorded.and_then(|s| s.secrets.as_ref()), synced_secrets);
    let properties = merged_with_recorded(
        recorded.and_then(|s| s.properties.as_ref()),
        synced_properties,
    );
    let name = config.metadata.name.as_deref().unwrap_or("unknown");
    let namespace = config.metadata.namespace.as_deref().unwrap_or("default");
    let api: kube::Api<SecretManagerConfig> = kube::Api::namespaced(ctx.client.clone(), namespace);
    let patch = serde_json::json!({
        "status": { "sync": { "secrets": secrets, "properties": properties } }
    });
    match api
        .patch_status(
            name,
            &PatchParams::apply("secret-manager-controller"),
            &Patch::Merge(patch),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(e).with_context(|| {
            format!("Failed to record sync state for SecretManagerConfig {namespace}/{name}")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{SecretManagerConfigStatus, SyncStatus};

    fn config(policy: Option<&str>, finalizers: &[&str]) -> SecretManagerConfig {
        let mut config: SecretManagerConfig = serde_json::from_value(serde_json::json!({
            "apiVersion": "secret-management.octopilot.io/v1beta1",
            "kind": "SecretManagerConfig",
            "metadata": { "name": "c", "namespace": "n" },
            "spec": {
                "sourceRef": { "kind": "GitRepository", "name": "r", "namespace": "n" },
                "provider": { "gcp": { "projectId": "p", "location": "us-east4" } },
                "secrets": { "environment": "dev" }
            }
        }))
        .expect("a minimal SecretManagerConfig");
        if let Some(policy) = policy {
            config.metadata.annotations = Some(
                [(DELETION_POLICY_ANNOTATION.to_string(), policy.to_string())]
                    .into_iter()
                    .collect(),
            );
        }
        if !finalizers.is_empty() {
            config.metadata.finalizers =
                Some(finalizers.iter().map(|f| (*f).to_string()).collect());
        }
        config
    }

    fn state(exists: bool) -> ResourceSyncState {
        ResourceSyncState {
            exists,
            update_count: 0,
        }
    }

    #[test]
    fn the_policy_is_orphan_unless_delete() {
        assert!(!deletes_secrets(&config(None, &[])), "off by default");
        for off in ["", "Orphan", "orphan", "false", "deleted"] {
            assert!(!deletes_secrets(&config(Some(off), &[])), "{off:?}");
        }
        for on in ["Delete", "delete", " DELETE "] {
            assert!(deletes_secrets(&config(Some(on), &[])), "{on:?}");
        }
    }

    #[test]
    fn the_finalizer_is_added_and_removed_without_touching_others() {
        let other = "other.io/keep";
        assert_eq!(
            finalizers_after(&config(None, &[other]), true),
            Some(vec![other.to_string(), FINALIZER.to_string()])
        );
        assert_eq!(
            finalizers_after(&config(None, &[other, FINALIZER]), true),
            None
        );
        assert_eq!(
            finalizers_after(&config(None, &[other, FINALIZER]), false),
            Some(vec![other.to_string()])
        );
        assert_eq!(finalizers_after(&config(None, &[other]), false), None);
        assert!(has_finalizer(&config(None, &[FINALIZER])));
        assert!(!has_finalizer(&config(None, &[other])));
    }

    #[test]
    fn only_secrets_recorded_as_existing_are_deleted() {
        let mut c = config(Some("Delete"), &[FINALIZER]);
        c.status = Some(SecretManagerConfigStatus {
            sync: Some(SyncStatus {
                secrets: Some(
                    [
                        ("b".to_string(), state(true)),
                        ("a".to_string(), state(true)),
                        ("gone".to_string(), state(false)),
                    ]
                    .into_iter()
                    .collect(),
                ),
                properties: None,
            }),
            ..Default::default()
        });
        assert_eq!(recorded_secrets(&c), vec!["a".to_string(), "b".to_string()]);
        assert!(recorded_secrets(&config(None, &[])).is_empty());
    }

    #[test]
    fn a_failed_sync_adds_to_what_is_recorded() {
        let recorded: HashMap<_, _> = [("old".to_string(), state(true))].into_iter().collect();
        let synced: HashMap<_, _> = [("new".to_string(), state(true))].into_iter().collect();
        let merged = merged_with_recorded(Some(&recorded), &synced);
        assert!(merged.contains_key("old") && merged.contains_key("new"));
        assert_eq!(merged_with_recorded(None, &synced).len(), 1);
    }
}
