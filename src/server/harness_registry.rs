use std::{io, sync::Arc};

use kiteframe_ai::ModelClient;

use crate::config::{ExternalHarnessCommands, ExternalHarnessEnvironments};
use crate::harness::{
    AcpHarnessPlugin, AcpLimits, BuiltinHarnessPlugin, HarnessProfile, HarnessRegistry,
    builtin_harness_profile,
};
use crate::store::{HarnessPluginRegistration, PostgresStore};

use super::shutdown::SHUTDOWN_GRACE;

const CODEX_ACP_PROFILE: &[u8] = include_bytes!("../../config/harness-profiles/codex-acp-v1.json");
const DEEPSEEK_ACP_PROFILE: &[u8] =
    include_bytes!("../../config/harness-profiles/deepseek-harness-acp-v1.json");
const CODEX_ACP_REPOSITORY: &str = "https://github.com/zed-industries/codex-acp.git";
const CODEX_ACP_REVISION: &str = "296069e841634cd4bb9bc4515602d836e49231ec";
const CODEX_ACP_DIGEST: &str = "90a4c4b57334a1c75da6b45ab43c801ed38cece5f097231071215eeb77f660dd";
const DEEPSEEK_ACP_REPOSITORY: &str = "https://github.com/deepseek-ai/deepseek-harness.git";
const DEEPSEEK_ACP_REVISION: &str = "141eb6fef83422698aef7a981029e843e8161534";
const DEEPSEEK_ACP_DIGEST: &str =
    "1e9857d42a3f060be63bf67d09026c4ec7466d861a31ff1e52c205bc16c6e2b3";

/// Builds the built-in profile for the commit this binary was compiled from.
/// A missing or malformed revision is an error, so a build without
/// `KITEFRAME_SOURCE_REVISION` cannot start.
pub(super) fn builtin_profile_from_attestation(
    source_revision: Option<&str>,
) -> Result<HarnessProfile, io::Error> {
    let source_revision = source_revision.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "KITEFRAME_SOURCE_REVISION must be set to the exact 40-hex Kiteframe commit at compile time",
        )
    })?;
    builtin_harness_profile(source_revision)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
}

fn external_profile(
    bytes: &[u8],
    id: &str,
    repository: &str,
    source_revision: &str,
    digest: &str,
) -> Result<HarnessProfile, io::Error> {
    let profile = HarnessProfile::from_json(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "harness_protocol_incompatible: checked-in external profile is invalid: {error}"
            ),
        )
    })?;
    if profile.id.as_str() != id
        || profile.source_repository != repository
        || profile.source_revision != source_revision
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "harness_protocol_incompatible: checked-in external profile attestation drifted",
        ));
    }
    let observed_digest = profile.digest().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "harness_protocol_incompatible: checked-in external profile digest failed: {error}"
            ),
        )
    })?;
    if observed_digest != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "harness_protocol_incompatible: checked-in external profile digest drifted",
        ));
    }
    Ok(profile)
}

/// Returns the checked-in Codex and DeepSeek ACP profiles, in that order.
/// Fails with `harness_protocol_incompatible` when a profile file no longer
/// matches its pinned identity, repository, revision, or digest.
pub fn external_acp_profiles() -> Result<(HarnessProfile, HarnessProfile), io::Error> {
    Ok((
        external_profile(
            CODEX_ACP_PROFILE,
            "codex-acp-v1",
            CODEX_ACP_REPOSITORY,
            CODEX_ACP_REVISION,
            CODEX_ACP_DIGEST,
        )?,
        external_profile(
            DEEPSEEK_ACP_PROFILE,
            "deepseek-harness-acp-v1",
            DEEPSEEK_ACP_REPOSITORY,
            DEEPSEEK_ACP_REVISION,
            DEEPSEEK_ACP_DIGEST,
        )?,
    ))
}

fn external_acp_limits() -> AcpLimits {
    AcpLimits {
        max_frame_bytes: 1024 * 1024,
        shutdown_grace: SHUTDOWN_GRACE,
        max_pre_accept_attempts: 3,
    }
}

async fn register_profile(
    store: &PostgresStore,
    profile: &HarnessProfile,
) -> Result<(), Box<dyn std::error::Error>> {
    store
        .register_harness_plugin(HarnessPluginRegistration {
            profile_id: profile.id.clone(),
            profile_digest: profile.digest()?,
            source_repository: profile.source_repository.clone(),
            source_revision: profile.source_revision.clone(),
            transport: profile.transport,
            enabled: true,
        })
        .await?;
    Ok(())
}

/// Registers the built-in plugin and every external ACP profile in the store,
/// and returns a registry that can run the built-in plugin and each external
/// profile that has a configured command. An external profile without a
/// command stays registered in the store, so routes that name it keep their
/// durable identity, but the registry cannot invoke it.
pub async fn configured_harness_registry(
    store: Arc<PostgresStore>,
    model: Arc<dyn ModelClient>,
    builtin_profile: HarnessProfile,
    external_commands: ExternalHarnessCommands,
    external_environments: ExternalHarnessEnvironments,
) -> Result<Arc<HarnessRegistry>, Box<dyn std::error::Error>> {
    let mut registry = HarnessRegistry::new();
    registry
        .register(Arc::new(BuiltinHarnessPlugin::new(
            builtin_profile.clone(),
            model,
        )))
        .await?;
    register_profile(store.as_ref(), &builtin_profile).await?;

    let (codex_profile, deepseek_profile) = external_acp_profiles()?;
    for (profile, command, environment) in [
        (
            codex_profile,
            external_commands.codex,
            external_environments.codex,
        ),
        (
            deepseek_profile,
            external_commands.deepseek,
            external_environments.deepseek,
        ),
    ] {
        register_profile(store.as_ref(), &profile).await?;
        let Some(command) = command else {
            continue;
        };
        let plugin = AcpHarnessPlugin::with_environment(
            profile.clone(),
            command,
            external_acp_limits(),
            environment.map_or_else(Default::default, |environment| environment.values()),
        );
        let pre_accept_attempt_limit = plugin.pre_accept_attempt_limit();
        registry
            .register_with_pre_accept_attempt_limit(Arc::new(plugin), pre_accept_attempt_limit)
            .await?;
    }
    Ok(Arc::new(registry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_startup_attestation_is_required_and_validated() {
        assert!(builtin_profile_from_attestation(None).is_err());
        assert!(builtin_profile_from_attestation(Some("invalid")).is_err());
        let profile =
            builtin_profile_from_attestation(Some("0123456789abcdef0123456789abcdef01234567"))
                .unwrap();
        assert_eq!(
            profile.source_revision,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            profile.id.as_str(),
            "builtin-v1-0123456789abcdef0123456789abcdef01234567"
        );
    }

    #[test]
    fn checked_in_external_profile_drift_is_a_protocol_incompatibility() {
        let error = external_profile(
            br#"{"id":"codex-acp-v1","transport":"acp_stdio"}"#,
            "codex-acp-v1",
            CODEX_ACP_REPOSITORY,
            CODEX_ACP_REVISION,
            CODEX_ACP_DIGEST,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("harness_protocol_incompatible:")
        );
    }
}
