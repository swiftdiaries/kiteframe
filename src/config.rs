use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::de::{Error as _, MapAccess, Visitor};

use crate::{
    PrincipalId, RuntimeCeilings, Secret, StoreLimits,
    harness::{HarnessProfileId, HarnessRouteTable},
};
use kiteframe_acp::AcpCommand;
use kiteframe_ai::{AnthropicMessagesConfig, ApiKey, ModelProviderConfig, ResponsesConfig};

const CODEX_ACP_COMMAND: &str = "KITEFRAME_CODEX_ACP_COMMAND_JSON";
const CODEX_ACP_SOURCE_REVISION: &str = "KITEFRAME_CODEX_ACP_SOURCE_REVISION";
const CODEX_ACP_ENV: &str = "KITEFRAME_CODEX_ACP_ENV_JSON";
const CODEX_ACP_REQUIRED_ENV: &str = "KITEFRAME_CODEX_ACP_REQUIRED_ENV_JSON";
const DEEPSEEK_ACP_COMMAND: &str = "KITEFRAME_DSH_ACP_COMMAND_JSON";
const DEEPSEEK_ACP_SOURCE_REVISION: &str = "KITEFRAME_DSH_ACP_SOURCE_REVISION";
const DEEPSEEK_ACP_ENV: &str = "KITEFRAME_DSH_ACP_ENV_JSON";
const DEEPSEEK_ACP_REQUIRED_ENV: &str = "KITEFRAME_DSH_ACP_REQUIRED_ENV_JSON";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalHarnessCommands {
    pub codex: Option<AcpCommand>,
    pub deepseek: Option<AcpCommand>,
}

#[derive(Clone, Default, Eq, PartialEq)]
pub struct AcpChildEnvironment {
    values: BTreeMap<OsString, OsString>,
    required: BTreeSet<String>,
}

impl AcpChildEnvironment {
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.values.contains_key(&OsString::from(key))
    }

    #[must_use]
    pub fn required_values_present(&self) -> bool {
        !self.required.is_empty() && self.required.iter().all(|key| self.contains_key(key))
    }

    #[must_use]
    pub fn values(&self) -> BTreeMap<OsString, OsString> {
        self.values.clone()
    }
}

impl fmt::Debug for AcpChildEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AcpChildEnvironment")
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .field("required", &self.required)
            .finish()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalHarnessEnvironments {
    pub codex: Option<AcpChildEnvironment>,
    pub deepseek: Option<AcpChildEnvironment>,
}

#[derive(Clone, Debug)]
pub enum HarnessMode {
    Stdio,
    Server { bind: std::net::SocketAddr },
}

#[derive(Clone)]
pub struct BearerBinding {
    pub secret: Secret,
    pub principal: PrincipalId,
}

impl BearerBinding {
    #[must_use]
    pub fn new(secret: Secret, principal: PrincipalId) -> Self {
        Self { secret, principal }
    }
}

impl fmt::Debug for BearerBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BearerBinding")
            .field("secret", &"[REDACTED]")
            .field("principal", &self.principal)
            .finish()
    }
}

#[derive(Clone)]
pub struct HarnessConfig {
    pub database_url: String,
    pub mode: HarnessMode,
    pub local_principal: Option<PrincipalId>,
    pub bearer_bindings: Vec<BearerBinding>,
    pub model: ModelProviderConfig,
    pub acp_v2_enabled: bool,
    pub max_remote_connections: usize,
    pub store_limits: StoreLimits,
    external_harness_commands: ExternalHarnessCommands,
    external_harness_environments: ExternalHarnessEnvironments,
    reasoning_harness_profile: Option<HarnessProfileId>,
    coding_harness_profile: Option<HarnessProfileId>,
}

impl fmt::Debug for HarnessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HarnessConfig")
            .field("database_url", &"[REDACTED]")
            .field("mode", &self.mode)
            .field("local_principal", &self.local_principal)
            .field("bearer_bindings", &self.bearer_bindings)
            .field("model", &self.model)
            .field("acp_v2_enabled", &self.acp_v2_enabled)
            .field("max_remote_connections", &self.max_remote_connections)
            .field("store_limits", &self.store_limits)
            .field("external_harness_commands", &"[REDACTED]")
            .field(
                "external_harness_environments",
                &self.external_harness_environments,
            )
            .field("reasoning_harness_profile", &self.reasoning_harness_profile)
            .field("coding_harness_profile", &self.coding_harness_profile)
            .finish()
    }
}

impl HarnessConfig {
    /// Reads the configuration from the process environment. A variable set to
    /// a value that is not UTF-8 is an error, not unset, so it cannot silently
    /// select a fallback such as the Responses variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        let mut not_unicode = None;
        let config = Self::from_values(|name| match std::env::var(name) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                not_unicode.get_or_insert_with(|| name.to_owned());
                None
            }
        });
        match not_unicode {
            Some(variable) => Err(ConfigError::NotUnicode { variable }),
            None => config,
        }
    }

    /// Builds a complete configuration with deterministic non-secret defaults for integration
    /// tests that only exercise deployment configuration parsing.
    pub fn from_test_values<K, V>(
        values: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self, ConfigError>
    where
        K: Into<String>,
        V: Into<String>,
    {
        let mut configured = HashMap::from([
            (
                "KITEFRAME_DATABASE_URL".to_owned(),
                "postgres://test".to_owned(),
            ),
            (
                "KITEFRAME_PRINCIPAL".to_owned(),
                "test-principal".to_owned(),
            ),
            (
                "KITEFRAME_RESPONSES_BASE_URL".to_owned(),
                "https://model.example/v1".to_owned(),
            ),
            (
                "KITEFRAME_RESPONSES_API_KEY".to_owned(),
                "test-model-key".to_owned(),
            ),
            (
                "KITEFRAME_RESPONSES_MODEL".to_owned(),
                "test-model".to_owned(),
            ),
        ]);
        configured.extend(
            values
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        Self::from_values(|name| configured.get(name).cloned())
    }

    #[must_use]
    pub fn external_harness_commands(&self) -> ExternalHarnessCommands {
        self.external_harness_commands.clone()
    }

    #[must_use]
    pub fn external_harness_environments(&self) -> ExternalHarnessEnvironments {
        self.external_harness_environments.clone()
    }

    #[must_use]
    pub fn harness_routes(&self, builtin_profile: HarnessProfileId) -> HarnessRouteTable {
        HarnessRouteTable::new(
            self.reasoning_harness_profile
                .clone()
                .unwrap_or_else(|| builtin_profile.clone()),
            self.coding_harness_profile
                .clone()
                .unwrap_or(builtin_profile),
        )
    }

    fn from_values(mut value: impl FnMut(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let database_url = value("KITEFRAME_DATABASE_URL")
            .or_else(|| value("DATABASE_URL"))
            .ok_or(ConfigError::MissingDatabaseUrl)?;
        let mode = match value("KITEFRAME_BIND") {
            Some(bind) => HarnessMode::Server {
                bind: bind.parse().map_err(|_| ConfigError::InvalidBind(bind))?,
            },
            None => HarnessMode::Stdio,
        };
        let configured_principal = value("KITEFRAME_PRINCIPAL")
            .map(PrincipalId::new)
            .transpose()
            .map_err(|error| ConfigError::InvalidPrincipal(error.to_string()))?;
        let legacy_token = value("KITEFRAME_BEARER_TOKEN");
        if legacy_token.is_some() != configured_principal.is_some()
            && value("KITEFRAME_BEARER_BINDINGS").is_none()
            && matches!(mode, HarnessMode::Server { .. })
        {
            return Err(ConfigError::IncompleteBearerAuthentication);
        }

        let bearer_bindings = match value("KITEFRAME_BEARER_BINDINGS") {
            Some(bindings) => parse_bindings(&bindings)?,
            None => match (legacy_token, configured_principal.clone()) {
                (Some(secret), Some(principal)) => {
                    validate_secret(&secret)?;
                    vec![BearerBinding::new(Secret::new(secret), principal)]
                }
                _ => Vec::new(),
            },
        };

        let local_principal = match mode {
            HarnessMode::Stdio => {
                Some(configured_principal.ok_or(ConfigError::MissingLocalPrincipal)?)
            }
            HarnessMode::Server { .. } => {
                if bearer_bindings.is_empty() {
                    return Err(ConfigError::MissingRemoteAuthentication);
                }
                if !parse_bool(value("KITEFRAME_TLS_TERMINATED").as_deref())? {
                    return Err(ConfigError::TlsTerminationRequired);
                }
                None
            }
        };

        let responses = [
            "KITEFRAME_RESPONSES_BASE_URL",
            "KITEFRAME_RESPONSES_API_KEY",
            "KITEFRAME_RESPONSES_MODEL",
        ]
        .map(&mut value);
        let model = match value(MODEL_CONFIG) {
            Some(_) if responses.iter().any(Option::is_some) => {
                return Err(ConfigError::ConflictingModelConfiguration);
            }
            Some(path) => {
                let text = std::fs::read_to_string(&path).map_err(|error| {
                    ConfigError::UnreadableModelConfig {
                        path: path.clone(),
                        kind: error.kind(),
                    }
                })?;
                parse_model_config(&text, &mut value)?
            }
            None => {
                let [Some(base_url), Some(api_key), Some(model)] = responses else {
                    return Err(ConfigError::MissingModelConfiguration);
                };
                ModelProviderConfig::OpenAiResponses(ResponsesConfig::new(
                    base_url,
                    ApiKey::new(api_key),
                    model,
                    DEFAULT_MODEL_TIMEOUT,
                    DEFAULT_MAX_RESPONSE_ITEM_BYTES,
                ))
            }
        };
        let acp_v2_enabled = parse_bool(value("KITEFRAME_ENABLE_ACP_V2").as_deref())?;
        if acp_v2_enabled && !cfg!(feature = "acp-v2") {
            return Err(ConfigError::AcpV2Unavailable);
        }
        let max_remote_connections = value("KITEFRAME_MAX_REMOTE_CONNECTIONS")
            .map(|value| value.parse::<usize>())
            .transpose()
            .map_err(|_| ConfigError::InvalidRemoteConnectionLimit)?
            .unwrap_or(64);
        if !(1..=4096).contains(&max_remote_connections) {
            return Err(ConfigError::InvalidRemoteConnectionLimit);
        }
        let store_limits = StoreLimits {
            max_active_sessions_per_principal: parse_quota(
                value("KITEFRAME_MAX_ACTIVE_SESSIONS_PER_PRINCIPAL"),
                64,
            )?,
            max_active_runs_per_session: parse_quota(
                value("KITEFRAME_MAX_ACTIVE_RUNS_PER_SESSION"),
                32,
            )?,
            max_open_permission_requests_per_session: parse_quota(
                value("KITEFRAME_MAX_OPEN_PERMISSION_REQUESTS_PER_SESSION"),
                32,
            )?,
            agent_runtime: {
                let defaults = RuntimeCeilings::default();
                RuntimeCeilings {
                    max_snapshot_bytes: parse_agent_runtime_ceiling(
                        value("KITEFRAME_AGENT_MAX_SNAPSHOT_BYTES"),
                        defaults.max_snapshot_bytes,
                    )?,
                    max_command_bytes: parse_agent_runtime_ceiling(
                        value("KITEFRAME_AGENT_MAX_COMMAND_BYTES"),
                        defaults.max_command_bytes,
                    )?,
                    max_commands_per_transition: parse_agent_runtime_ceiling(
                        value("KITEFRAME_AGENT_MAX_COMMANDS_PER_TRANSITION"),
                        defaults.max_commands_per_transition,
                    )?,
                    max_frames: parse_agent_runtime_ceiling(
                        value("KITEFRAME_AGENT_MAX_FRAMES"),
                        defaults.max_frames,
                    )?,
                    max_history_items_per_frame: parse_agent_runtime_ceiling(
                        value("KITEFRAME_AGENT_MAX_HISTORY_ITEMS_PER_FRAME"),
                        defaults.max_history_items_per_frame,
                    )?,
                }
            },
        };
        let (codex, codex_environment) = parse_external_harness(
            value(CODEX_ACP_COMMAND),
            value(CODEX_ACP_SOURCE_REVISION),
            value(CODEX_ACP_ENV),
            value(CODEX_ACP_REQUIRED_ENV),
            CODEX_ACP_COMMAND,
            CODEX_ACP_SOURCE_REVISION,
        )?;
        let (deepseek, deepseek_environment) = parse_external_harness(
            value(DEEPSEEK_ACP_COMMAND),
            value(DEEPSEEK_ACP_SOURCE_REVISION),
            value(DEEPSEEK_ACP_ENV),
            value(DEEPSEEK_ACP_REQUIRED_ENV),
            DEEPSEEK_ACP_COMMAND,
            DEEPSEEK_ACP_SOURCE_REVISION,
        )?;
        let external_harness_commands = ExternalHarnessCommands { codex, deepseek };
        let external_harness_environments = ExternalHarnessEnvironments {
            codex: codex_environment,
            deepseek: deepseek_environment,
        };
        let reasoning_harness_profile = parse_route(value("KITEFRAME_REASONING_HARNESS_PROFILE"))?;
        let coding_harness_profile = parse_route(value("KITEFRAME_CODING_HARNESS_PROFILE"))?;

        Ok(Self {
            database_url,
            mode,
            local_principal,
            bearer_bindings,
            model,
            acp_v2_enabled,
            max_remote_connections,
            store_limits,
            external_harness_commands,
            external_harness_environments,
            reasoning_harness_profile,
            coding_harness_profile,
        })
    }
}

fn parse_route(value: Option<String>) -> Result<Option<HarnessProfileId>, ConfigError> {
    value
        .map(HarnessProfileId::new)
        .transpose()
        .map_err(|_| ConfigError::InvalidHarnessRoute)
}

fn parse_external_harness(
    command: Option<String>,
    source_revision: Option<String>,
    environment: Option<String>,
    required_environment: Option<String>,
    command_name: &'static str,
    source_revision_name: &'static str,
) -> Result<(Option<AcpCommand>, Option<AcpChildEnvironment>), ConfigError> {
    match (command, source_revision) {
        (None, None) => {
            if environment.is_some() || required_environment.is_some() {
                return Err(ConfigError::ExternalHarnessEnvironmentWithoutCommand { command_name });
            }
            Ok((None, None))
        }
        (Some(_), None) | (None, Some(_)) => Err(ConfigError::IncompleteExternalHarnessCommand {
            command_name,
            source_revision_name,
        }),
        (Some(command), Some(source_revision)) => {
            if !is_full_revision(&source_revision) {
                return Err(ConfigError::InvalidExternalHarnessSourceRevision {
                    source_revision_name,
                });
            }
            let command: Vec<String> = serde_json::from_str(&command)
                .map_err(|_| ConfigError::InvalidExternalHarnessCommand { command_name })?;
            let (program, args) = command
                .split_first()
                .ok_or(ConfigError::InvalidExternalHarnessCommand { command_name })?;
            let environment =
                parse_child_environment(environment, required_environment, command_name)?;
            if is_bare_program(program) && !environment.as_ref().is_some_and(has_nonempty_path) {
                return Err(ConfigError::BareExternalHarnessCommandRequiresPath { command_name });
            }
            let Some(program) = resolve_program(program, args, environment.as_ref()) else {
                return Err(ConfigError::InvalidExternalHarnessCommand { command_name });
            };
            if !valid_literal_arguments(program.as_path(), args) {
                return Err(ConfigError::InvalidExternalHarnessCommand { command_name });
            }
            Ok((
                Some(AcpCommand {
                    program,
                    args: args.iter().map(OsString::from).collect(),
                    source_revision,
                }),
                environment,
            ))
        }
    }
}

fn parse_child_environment(
    environment: Option<String>,
    required_environment: Option<String>,
    command_name: &'static str,
) -> Result<Option<AcpChildEnvironment>, ConfigError> {
    let Some(environment) = environment else {
        if required_environment.is_some() {
            return Err(ConfigError::InvalidExternalHarnessEnvironment { command_name });
        }
        return Ok(None);
    };
    let values = parse_environment_object(&environment)
        .map_err(|_| ConfigError::InvalidExternalHarnessEnvironment { command_name })?;
    let required: Vec<String> = required_environment
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ConfigError::InvalidExternalHarnessEnvironment { command_name })?
        .unwrap_or_default();
    let required_count = required.len();
    let values = values
        .into_iter()
        .map(|(key, value)| {
            if !valid_environment_key(&key) || value.contains('\0') {
                return Err(ConfigError::InvalidExternalHarnessEnvironment { command_name });
            }
            Ok((OsString::from(key), OsString::from(value)))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let required = required.into_iter().collect::<BTreeSet<_>>();
    if required.iter().any(|key| !valid_environment_key(key))
        || required.len() != required_count
        || required.iter().any(|key| {
            !values.get(&OsString::from(key)).is_some_and(|value| {
                !value.is_empty() && !value.to_string_lossy().trim().is_empty()
            })
        })
    {
        return Err(ConfigError::InvalidExternalHarnessEnvironment { command_name });
    }
    Ok(Some(AcpChildEnvironment { values, required }))
}

fn parse_environment_object(value: &str) -> Result<BTreeMap<String, String>, serde_json::Error> {
    struct NoDuplicateObject;

    impl<'de> Visitor<'de> for NoDuplicateObject {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object with unique string keys and string values")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, String>()? {
                if values.insert(key.clone(), value).is_some() {
                    return Err(A::Error::custom("duplicate environment key"));
                }
            }
            Ok(values)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(value);
    let values = serde::de::Deserializer::deserialize_map(&mut deserializer, NoDuplicateObject)?;
    deserializer.end()?;
    Ok(values)
}

fn valid_environment_key(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_full_revision(value: &str) -> bool {
    value.len() == 40
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && !value.bytes().all(|byte| byte == b'0')
}

fn resolve_program(
    value: &str,
    arguments: &[String],
    environment: Option<&AcpChildEnvironment>,
) -> Option<PathBuf> {
    if !valid_literal(value) {
        return None;
    }
    let path = Path::new(value);
    let resolved = if path.is_absolute() {
        canonical_or_original(path)
    } else {
        let environment = environment?;
        resolve_bare_program(value, environment)?
    };
    if !resolved.is_absolute() || (!path.is_absolute() && path.components().count() != 1) {
        return None;
    }
    (!is_recognized_shell(&resolved, arguments)).then_some(resolved)
}

fn is_bare_program(value: &str) -> bool {
    !Path::new(value).is_absolute()
}

fn canonical_or_original(value: &Path) -> PathBuf {
    std::fs::canonicalize(value).unwrap_or_else(|_| value.to_path_buf())
}

fn resolve_bare_program(value: &str, environment: &AcpChildEnvironment) -> Option<PathBuf> {
    let path = environment.values.get(&OsString::from("PATH"))?;
    let components = std::env::split_paths(path).collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| component.as_os_str().is_empty() || !component.is_absolute())
    {
        return None;
    }
    components
        .into_iter()
        .map(|directory| directory.join(value))
        .find(|candidate| candidate.is_file())
        .map(|candidate| canonical_or_original(&candidate))
}

fn has_nonempty_path(environment: &AcpChildEnvironment) -> bool {
    let Some(path) = environment.values.get(&OsString::from("PATH")) else {
        return false;
    };
    !path.is_empty()
        && !path.to_string_lossy().trim().is_empty()
        && std::env::split_paths(path)
            .all(|component| component.is_absolute() && !component.as_os_str().is_empty())
}

fn is_shell_executable(value: &Path) -> bool {
    matches!(
        value.file_name().and_then(|name| name.to_str()),
        Some(
            "sh" | "bash"
                | "zsh"
                | "fish"
                | "dash"
                | "ksh"
                | "csh"
                | "tcsh"
                | "ash"
                | "hush"
                | "cmd"
                | "powershell"
                | "pwsh"
        )
    )
}

/// This blocks recognized shell and wrapper basenames only. Deployment controls direct argv and
/// source attestation; a renamed or shebang interpreter is not inferred from arbitrary programs.
fn is_recognized_shell(program: &Path, arguments: &[String]) -> bool {
    if is_shell_executable(program) {
        return true;
    }
    let basename = program.file_name().and_then(|name| name.to_str());
    match basename {
        // These launch another executable. Do not try to infer the wrapped command or source.
        Some("env" | "command") => true,
        Some("busybox") => arguments.iter().any(|argument| {
            argument == "--install"
                || argument.starts_with("--install=")
                || is_shell_executable(Path::new(argument))
        }),
        _ => false,
    }
}

fn valid_literal_arguments(program: &Path, arguments: &[String]) -> bool {
    let mut workspace_override = false;
    for (index, argument) in arguments.iter().enumerate() {
        if !valid_literal(argument) || contains_secret_argument(argument) {
            return false;
        }
        if workspace_override && !Path::new(argument).is_absolute() {
            return false;
        }
        workspace_override = is_workspace_override(argument);
        if let Some((flag, path)) = argument.split_once('=')
            && is_workspace_override(flag)
            && !Path::new(path).is_absolute()
        {
            return false;
        }
        if matches!(argument.as_str(), "-H" | "--header")
            && arguments
                .get(index + 1)
                .is_some_and(|value| is_secret_header(value))
        {
            return false;
        }
        if argument == "-u"
            && arguments
                .get(index + 1)
                .is_some_and(|value| value.contains(':'))
        {
            return false;
        }
    }
    !workspace_override && !is_recognized_shell(program, arguments)
}

fn valid_literal(value: &str) -> bool {
    !value.is_empty() && !value.contains('\0')
}

fn contains_secret_argument(value: &str) -> bool {
    let normalized = value.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "api-key",
        "api_key",
        "authorization",
        "key",
        "user",
    ]
    .iter()
    .any(|name| {
        normalized == format!("--{name}")
            || normalized.starts_with(&format!("--{name}="))
            || normalized.starts_with(&format!("--{name}:"))
    }) || normalized.starts_with("-u") && normalized.len() > 2
        || normalized.starts_with("-hauthorization:")
        || normalized.starts_with("-hproxy-authorization:")
        || normalized.starts_with("--header=authorization:")
        || normalized.starts_with("--header=proxy-authorization:")
        || is_secret_header(value)
        || has_url_userinfo(value)
        || has_secret_query_name(value)
}

fn is_secret_header(value: &str) -> bool {
    let normalized = value.trim_start().to_ascii_lowercase();
    normalized.starts_with("authorization:") || normalized.starts_with("proxy-authorization:")
}

fn has_url_userinfo(value: &str) -> bool {
    value.find("://").is_some_and(|scheme| {
        let authority = value[scheme + 3..]
            .split(['/', '?', '#'])
            .next()
            .expect("split always yields an authority");
        authority.contains('@')
    })
}

fn has_secret_query_name(value: &str) -> bool {
    let before_fragment = value.split('#').next().unwrap_or(value);
    let Some((_, query)) = before_fragment.split_once('?') else {
        return false;
    };
    query.split('&').any(|pair| {
        let key = pair.split_once('=').map_or(pair, |(key, _)| key);
        let Some(key) = percent_decode(key) else {
            return true;
        };
        matches!(
            key.to_ascii_lowercase().as_str(),
            "token"
                | "key"
                | "api_key"
                | "apikey"
                | "password"
                | "secret"
                | "auth"
                | "authorization"
        )
    })
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let high = *bytes.get(index + 1)?;
        let low = *bytes.get(index + 2)?;
        let high = (high as char).to_digit(16)?;
        let low = (low as char).to_digit(16)?;
        decoded.push((high * 16 + low) as u8);
        index += 3;
    }
    String::from_utf8(decoded).ok()
}

fn is_workspace_override(value: &str) -> bool {
    matches!(value, "--dir" | "--cwd" | "--workspace" | "--prefix" | "-C")
}

fn parse_quota(value: Option<String>, default: usize) -> Result<usize, ConfigError> {
    let value = value
        .map_or(Ok(default), |value| value.parse::<usize>())
        .map_err(|_| ConfigError::InvalidDeploymentQuota)?;
    if !(1..=4096).contains(&value) {
        return Err(ConfigError::InvalidDeploymentQuota);
    }
    Ok(value)
}

fn parse_agent_runtime_ceiling(
    value: Option<String>,
    default: usize,
) -> Result<usize, ConfigError> {
    let value = value
        .map_or(Ok(default), |value| value.parse::<usize>())
        .map_err(|_| ConfigError::InvalidAgentRuntimeCeiling)?;
    if !(1..=default).contains(&value) {
        return Err(ConfigError::InvalidAgentRuntimeCeiling);
    }
    Ok(value)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SerializedBinding {
    secret: String,
    principal: String,
}

fn parse_bindings(value: &str) -> Result<Vec<BearerBinding>, ConfigError> {
    let serialized: Vec<SerializedBinding> =
        serde_json::from_str(value).map_err(|_| ConfigError::InvalidBearerBindings)?;
    if serialized.is_empty() {
        return Err(ConfigError::MissingRemoteAuthentication);
    }
    let mut secrets = HashSet::new();
    serialized
        .into_iter()
        .map(|binding| {
            validate_secret(&binding.secret)?;
            if !secrets.insert(binding.secret.clone()) {
                return Err(ConfigError::DuplicateBearerSecret);
            }
            let principal = PrincipalId::new(binding.principal)
                .map_err(|error| ConfigError::InvalidPrincipal(error.to_string()))?;
            Ok(BearerBinding::new(Secret::new(binding.secret), principal))
        })
        .collect()
}

fn validate_secret(secret: &str) -> Result<(), ConfigError> {
    if secret.is_empty() {
        Err(ConfigError::EmptyBearerSecret)
    } else {
        Ok(())
    }
}

const MODEL_CONFIG: &str = "KITEFRAME_MODEL_CONFIG";
const DEFAULT_MODEL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAX_RESPONSE_ITEM_BYTES: usize = 1024 * 1024;
const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// Variables that hold Kiteframe's own secrets, including the ACP child
/// environments, which carry other providers' credentials. `apiKeyEnv` must
/// not name one, or Kiteframe would send that secret to the provider as its
/// key. The `*_REQUIRED_ENV_JSON` variables hold only key names.
const KITEFRAME_SECRET_VARIABLES: [&str; 6] = [
    "DATABASE_URL",
    "KITEFRAME_DATABASE_URL",
    "KITEFRAME_BEARER_TOKEN",
    "KITEFRAME_BEARER_BINDINGS",
    CODEX_ACP_ENV,
    DEEPSEEK_ACP_ENV,
];

/// The `api` field of the model provider file named by
/// `KITEFRAME_MODEL_CONFIG`, which selects the wire protocol and so the
/// fields the rest of the file may hold.
///
/// The file is read twice, once for `api` and once as that protocol's file,
/// rather than as one internally tagged enum: such an enum buffers its input,
/// so a wrong type or duplicate key reports line 0, column 0.
#[derive(serde::Deserialize)]
struct ModelConfigApi {
    api: ModelApi,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ModelApi {
    OpenaiResponses,
    AnthropicMessages,
}

/// An `openai-responses` model provider file. It holds no secret:
/// `apiKeyEnv` names the variable that holds the key.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResponsesFile {
    #[serde(rename = "api")]
    _api: serde::de::IgnoredAny,
    base_url: String,
    model: String,
    api_key_env: String,
    timeout_seconds: Option<u64>,
    max_response_item_bytes: Option<usize>,
}

/// An `anthropic-messages` model provider file. It holds no secret:
/// `apiKeyEnv` names the variable that holds the key.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MessagesFile {
    #[serde(rename = "api")]
    _api: serde::de::IgnoredAny,
    base_url: String,
    model: String,
    api_key_env: String,
    max_tokens: Option<u32>,
    timeout_seconds: Option<u64>,
    max_response_item_bytes: Option<usize>,
}

fn parse_model_config(
    text: &str,
    mut value: impl FnMut(&str) -> Option<String>,
) -> Result<ModelProviderConfig, ConfigError> {
    // Report only the position: a serde message can quote the offending value.
    let position = |error: serde_json::Error| ConfigError::InvalidModelConfig {
        line: error.line(),
        column: error.column(),
    };
    let mut api_key = |variable: String| {
        if variable.is_empty() || KITEFRAME_SECRET_VARIABLES.contains(&variable.as_str()) {
            return Err(ConfigError::ForbiddenModelApiKeyEnv { variable });
        }
        value(&variable)
            .map(ApiKey::new)
            .ok_or(ConfigError::MissingModelApiKey { variable })
    };
    let timeout = |seconds: Option<u64>| seconds.map_or(DEFAULT_MODEL_TIMEOUT, Duration::from_secs);
    let api = serde_json::from_str::<ModelConfigApi>(text)
        .map_err(position)?
        .api;
    Ok(match api {
        ModelApi::OpenaiResponses => {
            let file: ResponsesFile = serde_json::from_str(text).map_err(position)?;
            ModelProviderConfig::OpenAiResponses(ResponsesConfig::new(
                file.base_url,
                api_key(file.api_key_env)?,
                file.model,
                timeout(file.timeout_seconds),
                file.max_response_item_bytes
                    .unwrap_or(DEFAULT_MAX_RESPONSE_ITEM_BYTES),
            ))
        }
        ModelApi::AnthropicMessages => {
            let file: MessagesFile = serde_json::from_str(text).map_err(position)?;
            ModelProviderConfig::AnthropicMessages(AnthropicMessagesConfig::new(
                file.base_url,
                api_key(file.api_key_env)?,
                file.model,
                file.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS),
                timeout(file.timeout_seconds),
                file.max_response_item_bytes
                    .unwrap_or(DEFAULT_MAX_RESPONSE_ITEM_BYTES),
            ))
        }
    })
}

fn parse_bool(value: Option<&str>) -> Result<bool, ConfigError> {
    match value {
        None | Some("0" | "false" | "FALSE") => Ok(false),
        Some("1" | "true" | "TRUE") => Ok(true),
        Some(_) => Err(ConfigError::InvalidBoolean),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("KITEFRAME_DATABASE_URL or DATABASE_URL must be configured")]
    MissingDatabaseUrl,
    #[error("invalid KITEFRAME_BIND: {0}")]
    InvalidBind(String),
    #[error("invalid configured principal: {0}")]
    InvalidPrincipal(String),
    #[error("KITEFRAME_PRINCIPAL must be configured for stdio mode")]
    MissingLocalPrincipal,
    #[error("KITEFRAME_BEARER_TOKEN and KITEFRAME_PRINCIPAL must be configured together")]
    IncompleteBearerAuthentication,
    #[error("remote server mode requires one or more bearer bindings")]
    MissingRemoteAuthentication,
    #[error("KITEFRAME_BEARER_BINDINGS must be a JSON array of secret/principal objects")]
    InvalidBearerBindings,
    #[error("bearer secrets must be non-empty")]
    EmptyBearerSecret,
    #[error("bearer secrets must be unique")]
    DuplicateBearerSecret,
    #[error("remote mode requires KITEFRAME_TLS_TERMINATED=true")]
    TlsTerminationRequired,
    #[error("configuration boolean must be true, false, 1, or 0")]
    InvalidBoolean,
    #[error(
        "set KITEFRAME_MODEL_CONFIG to a model provider file, or set KITEFRAME_RESPONSES_BASE_URL, KITEFRAME_RESPONSES_API_KEY, and KITEFRAME_RESPONSES_MODEL"
    )]
    MissingModelConfiguration,
    #[error("set either KITEFRAME_MODEL_CONFIG or the KITEFRAME_RESPONSES_ variables, not both")]
    ConflictingModelConfiguration,
    #[error("cannot read the KITEFRAME_MODEL_CONFIG file {path}: {kind}")]
    UnreadableModelConfig {
        path: String,
        kind: std::io::ErrorKind,
    },
    #[error(
        "the KITEFRAME_MODEL_CONFIG file is not a valid model provider configuration at line {line}, column {column}"
    )]
    InvalidModelConfig { line: usize, column: usize },
    #[error("{variable}, named by apiKeyEnv in the KITEFRAME_MODEL_CONFIG file, must be set")]
    MissingModelApiKey { variable: String },
    #[error(
        "apiKeyEnv in the KITEFRAME_MODEL_CONFIG file must name the provider key variable, not {variable:?}"
    )]
    ForbiddenModelApiKeyEnv { variable: String },
    #[error("{variable} must be valid UTF-8")]
    NotUnicode { variable: String },
    #[error("ACP v2 was requested but the binary was not built with the acp-v2 feature")]
    AcpV2Unavailable,
    #[error("KITEFRAME_MAX_REMOTE_CONNECTIONS must be between 1 and 4096")]
    InvalidRemoteConnectionLimit,
    #[error("deployment quota values must be between 1 and 4096")]
    InvalidDeploymentQuota,
    #[error("agent runtime ceilings must be between 1 and their hard maximum")]
    InvalidAgentRuntimeCeiling,
    #[error("{command_name} and {source_revision_name} must be configured together")]
    IncompleteExternalHarnessCommand {
        command_name: &'static str,
        source_revision_name: &'static str,
    },
    #[error("{command_name} must be a safe non-empty JSON string array")]
    InvalidExternalHarnessCommand { command_name: &'static str },
    #[error("{source_revision_name} must be a nonzero full 40-hex commit hash")]
    InvalidExternalHarnessSourceRevision { source_revision_name: &'static str },
    #[error("{command_name} environment is configured without its command")]
    ExternalHarnessEnvironmentWithoutCommand { command_name: &'static str },
    #[error("{command_name} environment must be a safe JSON object with its required key list")]
    InvalidExternalHarnessEnvironment { command_name: &'static str },
    #[error("{command_name} is a bare executable and requires explicit PATH in its environment")]
    BareExternalHarnessCommandRequiresPath { command_name: &'static str },
    #[error("configured harness route profile id is invalid")]
    InvalidHarnessRoute,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{ConfigError, HarnessConfig, HarnessMode};
    use crate::RuntimeCeilings;

    fn config(values: &[(&str, &str)]) -> Result<HarnessConfig, ConfigError> {
        let values = values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<HashMap<_, _>>();
        HarnessConfig::from_values(|name| values.get(name).cloned())
    }

    fn model_values() -> [(&'static str, &'static str); 3] {
        [
            ("KITEFRAME_RESPONSES_BASE_URL", "https://model.example/v1"),
            ("KITEFRAME_RESPONSES_API_KEY", "model-sentinel-secret"),
            ("KITEFRAME_RESPONSES_MODEL", "test-model"),
        ]
    }

    #[test]
    fn agent_runtime_ceilings_can_only_lower_the_hard_maxima() {
        let mut values = vec![
            ("DATABASE_URL", "postgres://localhost/kiteframe"),
            ("KITEFRAME_PRINCIPAL", "local-user"),
            ("KITEFRAME_AGENT_MAX_SNAPSHOT_BYTES", "131072"),
            ("KITEFRAME_AGENT_MAX_COMMAND_BYTES", "32768"),
            ("KITEFRAME_AGENT_MAX_COMMANDS_PER_TRANSITION", "32"),
            ("KITEFRAME_AGENT_MAX_FRAMES", "128"),
            ("KITEFRAME_AGENT_MAX_HISTORY_ITEMS_PER_FRAME", "128"),
        ];
        values.extend(model_values());
        assert_eq!(
            config(&values).unwrap().store_limits.agent_runtime,
            RuntimeCeilings {
                max_snapshot_bytes: 131_072,
                max_command_bytes: 32_768,
                max_commands_per_transition: 32,
                max_frames: 128,
                max_history_items_per_frame: 128,
            },
        );

        for (name, invalid) in [
            ("KITEFRAME_AGENT_MAX_SNAPSHOT_BYTES", "262145"),
            ("KITEFRAME_AGENT_MAX_COMMAND_BYTES", "65537"),
            ("KITEFRAME_AGENT_MAX_COMMANDS_PER_TRANSITION", "65"),
            ("KITEFRAME_AGENT_MAX_FRAMES", "257"),
            ("KITEFRAME_AGENT_MAX_HISTORY_ITEMS_PER_FRAME", "257"),
            ("KITEFRAME_AGENT_MAX_FRAMES", "0"),
            ("KITEFRAME_AGENT_MAX_FRAMES", "not-a-number"),
        ] {
            let mut invalid_values = vec![
                ("DATABASE_URL", "postgres://localhost/kiteframe"),
                ("KITEFRAME_PRINCIPAL", "local-user"),
                (name, invalid),
            ];
            invalid_values.extend(model_values());
            assert!(matches!(
                config(&invalid_values),
                Err(ConfigError::InvalidAgentRuntimeCeiling),
            ));
        }
    }

    #[test]
    fn stdio_requires_a_local_principal_and_model_configuration() {
        let mut values = vec![("DATABASE_URL", "postgres://db-secret@localhost/kiteframe")];
        values.extend(model_values());
        assert!(matches!(
            config(&values),
            Err(ConfigError::MissingLocalPrincipal)
        ));
        values.push(("KITEFRAME_PRINCIPAL", "local-user"));
        let configured = config(&values).expect("stdio config");
        assert!(matches!(configured.mode, HarnessMode::Stdio));
        assert_eq!(configured.local_principal.unwrap().as_str(), "local-user");
    }

    #[test]
    fn remote_requires_tls_and_accepts_a_binding_set_without_a_body_principal() {
        let bindings = r#"[{"secret":"first-secret","principal":"alice"},{"secret":"second-secret","principal":"bob"}]"#;
        let mut values = vec![
            ("DATABASE_URL", "postgres://localhost/kiteframe"),
            ("KITEFRAME_BIND", "127.0.0.1:0"),
            ("KITEFRAME_BEARER_BINDINGS", bindings),
        ];
        values.extend(model_values());
        assert!(matches!(
            config(&values),
            Err(ConfigError::TlsTerminationRequired)
        ));
        values.push(("KITEFRAME_TLS_TERMINATED", "true"));
        let configured = config(&values).expect("remote config");
        assert!(configured.local_principal.is_none());
        assert_eq!(configured.bearer_bindings.len(), 2);
    }

    #[test]
    fn debug_output_redacts_database_model_and_bearer_secrets() {
        let bindings = r#"[{"secret":"bearer-sentinel-secret","principal":"alice"}]"#;
        let mut values = vec![
            (
                "DATABASE_URL",
                "postgres://database-sentinel-secret@localhost/kiteframe",
            ),
            ("KITEFRAME_BIND", "127.0.0.1:0"),
            ("KITEFRAME_BEARER_BINDINGS", bindings),
            ("KITEFRAME_TLS_TERMINATED", "true"),
        ];
        values.extend(model_values());
        let debug = format!("{:?}", config(&values).expect("config"));
        for secret in [
            "database-sentinel-secret",
            "model-sentinel-secret",
            "bearer-sentinel-secret",
        ] {
            assert!(!debug.contains(secret), "debug output leaked {secret}");
        }
    }

    #[test]
    fn model_provider_file_selects_the_api_and_reads_the_named_key() {
        let key =
            |name: &str| (name == "PROVIDER_KEY").then(|| "anthropic-sentinel-secret".to_owned());
        let example = include_str!("../config/model-provider.example.json")
            .replace("KITEFRAME_ANTHROPIC_API_KEY", "PROVIDER_KEY");
        let configured = super::parse_model_config(&example, key).expect("example file");
        assert!(matches!(
            configured,
            kiteframe_ai::ModelProviderConfig::AnthropicMessages(_)
        ));
        assert!(!format!("{configured:?}").contains("anthropic-sentinel-secret"));

        let responses = r#"{"api":"openai-responses","baseUrl":"https://model.example/v1","model":"m","apiKeyEnv":"PROVIDER_KEY"}"#;
        assert!(matches!(
            super::parse_model_config(responses, key),
            Ok(kiteframe_ai::ModelProviderConfig::OpenAiResponses(_))
        ));

        assert!(matches!(
            super::parse_model_config(&example.replace("PROVIDER_KEY", "UNSET_KEY"), key),
            Err(ConfigError::MissingModelApiKey { variable }) if variable == "UNSET_KEY"
        ));
        for invalid in [
            // maxTokens belongs to anthropic-messages only.
            r#"{"api":"openai-responses","baseUrl":"https://x/v1","model":"m","apiKeyEnv":"PROVIDER_KEY","maxTokens":1}"#,
            // A key written into the file is refused rather than ignored.
            r#"{"api":"anthropic-messages","baseUrl":"https://x/v1","model":"m","apiKeyEnv":"PROVIDER_KEY","apiKey":"sk-inline"}"#,
            r#"{"api":"google-generative-ai","baseUrl":"https://x/v1","model":"m","apiKeyEnv":"PROVIDER_KEY"}"#,
            r#"{"api":"anthropic-messages","baseUrl":"https://x/v1","model":"m"}"#,
        ] {
            let error = super::parse_model_config(invalid, key).expect_err(invalid);
            assert!(
                matches!(error, ConfigError::InvalidModelConfig { .. }),
                "{invalid}"
            );
            assert!(!error.to_string().contains("sk-inline"));
        }

        // apiKeyEnv must not send Kiteframe's own secrets to the provider,
        // even when the named variable is set.
        let any_key = |_: &str| Some("kiteframe-sentinel-secret".to_owned());
        for variable in [
            "",
            "DATABASE_URL",
            "KITEFRAME_DATABASE_URL",
            "KITEFRAME_BEARER_TOKEN",
            "KITEFRAME_BEARER_BINDINGS",
            "KITEFRAME_CODEX_ACP_ENV_JSON",
            "KITEFRAME_DSH_ACP_ENV_JSON",
        ] {
            let file = responses.replace("PROVIDER_KEY", variable);
            assert!(
                matches!(
                    super::parse_model_config(&file, any_key),
                    Err(ConfigError::ForbiddenModelApiKeyEnv { variable: named }) if named == variable
                ),
                "{variable}"
            );
        }
    }

    #[test]
    fn model_provider_file_errors_report_where_without_the_value() {
        // Each file is wrong on the given line: a wrong type, a duplicate
        // key, and an unknown api.
        for (file, line) in [
            (
                "{\"api\":\"anthropic-messages\",\n\"baseUrl\":\"https://x/v1\",\"model\":\"m\",\n\"apiKeyEnv\":\"PROVIDER_KEY\",\n\"timeoutSeconds\":\"sk-inline\"}",
                4,
            ),
            (
                "{\"api\":\"openai-responses\",\n\"baseUrl\":\"https://x/v1\",\n\"model\":\"m\",\"model\":\"sk-inline\",\"apiKeyEnv\":\"PROVIDER_KEY\"}",
                3,
            ),
            ("{\"baseUrl\":\"https://x/v1\",\n\"api\":\"sk-inline\"}", 2),
        ] {
            let error =
                super::parse_model_config(file, |_| Some("key".to_owned())).expect_err(file);
            assert!(
                matches!(error, ConfigError::InvalidModelConfig { line: l, column } if l == line && column > 0),
                "{file}: {error:?}"
            );
            assert!(!error.to_string().contains("sk-inline"));
        }
    }

    #[test]
    fn model_provider_comes_from_the_file_or_the_responses_variables_not_both() {
        let base = [
            ("DATABASE_URL", "postgres://localhost/kiteframe"),
            ("KITEFRAME_PRINCIPAL", "local-user"),
        ];
        let configured = config(&[&base[..], &model_values()[..]].concat()).expect("responses");
        assert!(matches!(
            configured.model,
            kiteframe_ai::ModelProviderConfig::OpenAiResponses(_)
        ));
        let example = [
            (
                "KITEFRAME_MODEL_CONFIG",
                "config/model-provider.example.json",
            ),
            ("KITEFRAME_ANTHROPIC_API_KEY", "anthropic-sentinel-secret"),
        ];
        let configured = config(&[&base[..], &example[..]].concat()).expect("file");
        assert!(matches!(
            configured.model,
            kiteframe_ai::ModelProviderConfig::AnthropicMessages(_)
        ));
        assert!(matches!(
            config(&[&base[..], &example[..], &model_values()[2..]].concat()),
            Err(ConfigError::ConflictingModelConfiguration)
        ));
        assert!(matches!(
            config(
                &[
                    &base[..],
                    &[("KITEFRAME_MODEL_CONFIG", "config/absent.json")][..]
                ]
                .concat()
            ),
            Err(ConfigError::UnreadableModelConfig { .. })
        ));
        assert!(matches!(
            config(&base),
            Err(ConfigError::MissingModelConfiguration)
        ));
    }

    #[test]
    fn remote_connection_limit_is_bounded_and_configurable() {
        let bindings = r#"[{"secret":"secret","principal":"alice"}]"#;
        let mut values = vec![
            ("DATABASE_URL", "postgres://localhost/kiteframe"),
            ("KITEFRAME_BIND", "127.0.0.1:0"),
            ("KITEFRAME_BEARER_BINDINGS", bindings),
            ("KITEFRAME_TLS_TERMINATED", "true"),
            ("KITEFRAME_MAX_REMOTE_CONNECTIONS", "7"),
        ];
        values.extend(model_values());
        assert_eq!(config(&values).unwrap().max_remote_connections, 7);
        for invalid in ["0", "4097", "not-a-number"] {
            let mut invalid_values = values.clone();
            invalid_values.retain(|(key, _)| *key != "KITEFRAME_MAX_REMOTE_CONNECTIONS");
            invalid_values.push(("KITEFRAME_MAX_REMOTE_CONNECTIONS", invalid));
            assert!(matches!(
                config(&invalid_values),
                Err(ConfigError::InvalidRemoteConnectionLimit)
            ));
        }
    }

    #[test]
    fn deployment_quotas_are_bounded_and_configurable() {
        let mut values = vec![
            ("DATABASE_URL", "postgres://localhost/kiteframe"),
            ("KITEFRAME_PRINCIPAL", "local-user"),
            ("KITEFRAME_MAX_ACTIVE_SESSIONS_PER_PRINCIPAL", "7"),
            ("KITEFRAME_MAX_ACTIVE_RUNS_PER_SESSION", "8"),
            ("KITEFRAME_MAX_OPEN_PERMISSION_REQUESTS_PER_SESSION", "9"),
        ];
        values.extend(model_values());
        let limits = config(&values).expect("config").store_limits;
        assert_eq!(limits.max_active_sessions_per_principal, 7);
        assert_eq!(limits.max_active_runs_per_session, 8);
        assert_eq!(limits.max_open_permission_requests_per_session, 9);
        values.retain(|(key, _)| *key != "KITEFRAME_MAX_ACTIVE_RUNS_PER_SESSION");
        values.push(("KITEFRAME_MAX_ACTIVE_RUNS_PER_SESSION", "0"));
        assert!(matches!(
            config(&values),
            Err(ConfigError::InvalidDeploymentQuota)
        ));
    }
}
