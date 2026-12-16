/// Defines the API contract between the backend and plugins.
///
/// This module contains structures and validation logic for plugin manifests, endpoints, and requests/responses.
/// It enforces versioning, naming conventions, and security constraints for plugin endpoints.
///
/// # Plugin Contract Version
/// - Current version: [`PLUGIN_CONTRACT_VERSION`] (12)
/// - Maximum request body size: [`MAX_PLUGIN_REQUEST_BODY_BYTES`] (64 MiB)
///
/// # Key Types
/// - [`PluginManifest`]: Describes a plugin's metadata and endpoints
/// - [`PluginEndpointDescriptor`]: Defines an individual API endpoint
/// - [`PluginEndpointRequest`]/[`PluginEndpointResponse`]: Request/response structures
/// - [`PluginSessionContext`]: Sanitized lifecycle context for discarded sessions
/// - [`PluginCatalog`]: Aggregates multiple plugins with validation and deduplication
///
/// # Validation
/// The catalog validates:
/// - No duplicate plugin names (case-insensitive)
/// - No conflicting routes across plugins
/// - Valid identifiers, paths, and media types
/// - No reserved route collisions
/// - Proper request body configuration
///
/// # Example
/// ```ignore
/// let mut plugin = PluginManifest::new("MyPlugin", "1.0.0", PluginKind::Domain)
///     .with_description("Provides access to the domain data managed by this plugin.");
/// plugin.endpoints.push(
///     PluginEndpointDescriptor::get("list", "/items")
///         .documented("Items", "List all items", Some("Returns a JSON array"))
/// );
/// let catalog = PluginCatalog::from_manifests([plugin])?;
/// ```
use DatabaseContracts::{ DatabaseError, DatabaseRequest, DatabaseResponse };
use PluginAbi::{
    AbiBuffer,
    AbiSlice,
    PluginCancellationV2,
    PluginDatabaseExecuteFnV2,
    PluginFreeBufferFnV2,
    PluginHostServicesV2,
    PLUGIN_ABI_VERSION_V2,
};
use serde::{ Deserialize, Serialize };
use serde_json::Value;
use std::{
    cell::RefCell,
    future::Future,
    collections::{ BTreeMap, BTreeSet },
    fmt,
    path::{ Path, PathBuf },
    sync::OnceLock,
};
use uuid::Uuid;

pub const PLUGIN_CONTRACT_VERSION: u32 = 12;
/// First manifest contract version that supports endpoint authorization metadata.
pub const PLUGIN_ENDPOINT_AUTHORIZATION_CONTRACT_VERSION: u32 = 10;
/// First manifest contract version that supports process- and template-scoped UMA claims.
pub const PLUGIN_ENDPOINT_SCOPED_AUTHORIZATION_CONTRACT_VERSION: u32 = 11;
/// First contract version that supports optional endpoint error display handling.
pub const PLUGIN_ENDPOINT_ERROR_DISPLAY_HANDLING_CONTRACT_VERSION: u32 = 12;
/// Oldest logical manifest contract version still accepted by this host.
pub const MIN_SUPPORTED_PLUGIN_CONTRACT_VERSION: u32 = 8;
/// Maximum length of the optional, plain-text plugin summary shown in API documentation.
pub const MAX_PLUGIN_DESCRIPTION_CHARS: usize = 500;
pub const JSON_BODY_LIMIT: u64 = 2 * 1024 * 1024;
pub const MAX_PLUGIN_REQUEST_BODY_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_PLUGIN_OPENAPI_EXAMPLE_BYTES: usize = 128 * 1024;

/// Internal alias for the stable ABI callback types. These are no longer used to expose Rust
/// contract objects across the dynamic-library boundary; payloads are serialized bytes.
pub type PluginDatabaseExecuteFn = PluginDatabaseExecuteFnV2;
pub type PluginFreeBufferFn = PluginFreeBufferFnV2;

/// Cooperative cancellation state exposed to Rust plugin implementations.
///
/// The value is a lightweight view over the ABI-owned cancellation callback and is only valid
/// during the plugin operation that received it.
#[derive(Clone, Copy)]
pub struct PluginCancellation {
    abi: PluginCancellationV2,
}

impl PluginCancellation {
    pub fn from_abi(abi: PluginCancellationV2) -> Self {
        Self { abi }
    }

    pub fn uncancelled() -> Self {
        Self::from_abi(PluginCancellationV2 {
            context: std::ptr::null(),
            is_cancelled: never_cancelled,
        })
    }

    pub fn as_abi(&self) -> PluginCancellationV2 {
        self.abi
    }

    pub fn is_cancelled(&self) -> bool {
        unsafe { (self.abi.is_cancelled)(self.abi.context) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLogLevel {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

pub type PluginLogFn = PluginAbi::PluginLogFnV2;

#[derive(Clone, Copy)]
pub struct PluginLogger {
    pub emit: PluginLogFn,
}

impl PluginLogger {
    pub fn log(&self, level: PluginLogLevel, message: &str) {
        unsafe {
            (self.emit)(level as u8, AbiSlice::from_bytes(message.as_bytes()));
        }
    }
}

#[derive(Clone, Copy)]
pub struct PluginDatabaseCapability {
    pub execute: PluginDatabaseExecuteFn,
    pub free: PluginFreeBufferFn,
}

/// Host services used internally by the Rust `IPlugin` implementation. The dynamic-library ABI
/// uses `PluginAbi::PluginHostServicesV2` instead; this type is reconstructed inside the plugin
/// and therefore never crosses the ABI boundary.
#[derive(Clone)]
pub struct PluginHostServices {
    pub version: u32,
    pub logger: PluginLogger,
    pub database: Option<PluginDatabaseCapability>,
    plugin_directory: Option<PathBuf>,
}

impl PluginHostServices {
    pub fn from_abi(host: PluginHostServicesV2) -> Option<Self> {
        if host.abi_version != PLUGIN_ABI_VERSION_V2 || !host.is_compatible() {
            return None;
        }

        let plugin_directory = if host.plugin_directory.len == 0 {
            None
        } else {
            let bytes = (unsafe { host.plugin_directory.to_vec() })?;
            let value = String::from_utf8(bytes).ok()?;
            Some(PathBuf::from(value))
        };

        let database = match (host.database, host.database_free) {
            (Some(execute), Some(free)) => Some(PluginDatabaseCapability { execute, free }),
            (None, None) => None,
            _ => {
                return None;
            }
        };

        Some(Self {
            version: host.abi_version,
            logger: PluginLogger { emit: host.logger.emit },
            database,
            plugin_directory,
        })
    }

    /// Returns the reserved configuration directory for a plugin.
    ///
    /// The host supplies the shared plugin deployment root (the directory containing the
    /// domain-plugin libraries). Plugin-owned configuration is deployed below
    /// `<plugin-root>/_configuration/<plugin-name>/`.
    ///
    /// `plugin_name` must be a single normal path component. Invalid names are rejected so a
    /// plugin cannot use this helper to escape the reserved configuration root.
    pub fn plugin_configuration_directory(&self, plugin_name: &str) -> Option<PathBuf> {
        use std::path::Component;

        let mut components = Path::new(plugin_name).components();
        let is_single_normal_component = matches!(components.next(), Some(Component::Normal(_)))
            && components.next().is_none()
            && !plugin_name.contains('/')
            && !plugin_name.contains('\\');
        if !is_single_normal_component {
            return None;
        }

        self.plugin_directory
            .as_ref()
            .map(|directory| directory.join("_configuration").join(plugin_name))
    }

    pub fn plugin_directory(&self) -> Option<PathBuf> {
        self.plugin_directory.clone()
    }
}

struct HostForwardingLogger {
    logger: PluginLogger,
}

impl log::Log for HostForwardingLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Trace
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }

        let level = match record.level() {
            log::Level::Error => PluginLogLevel::Error,
            log::Level::Warn => PluginLogLevel::Warn,
            log::Level::Info => PluginLogLevel::Info,
            log::Level::Debug => PluginLogLevel::Debug,
            log::Level::Trace => PluginLogLevel::Trace,
        };

        let message = match current_request_correlation_id() {
            Some(request_id) => format!(
                "[{}] request_id={} {}",
                record.target(),
                request_id,
                record.args()
            ),
            None => format!("[{}] {}", record.target(), record.args()),
        };
        self.logger.log(level, &message);
    }

    fn flush(&self) {}
}

static HOST_FORWARDING_LOGGER: OnceLock<HostForwardingLogger> = OnceLock::new();
static HOST_FORWARDING_LOGGER_INSTALLED: OnceLock<bool> = OnceLock::new();

/// Installs the SDK's forwarding logger for this loaded plugin image.
///
/// Rust's `log` facade permits only one logger per image/process. Consequently the first
/// initialization binds the image to one host callback; later plugin instances are accepted only
/// when they provide that same callback. A different callback is rejected instead of silently
/// routing its messages to the first instance's logger. `PluginHost` currently supplies one stable
/// callback for all host instances, so their messages intentionally share the application logger.
pub fn initialize_plugin_logging(host: PluginHostServices) -> bool {
    if host.version != PLUGIN_ABI_VERSION_V2 {
        return false;
    }

    let logger = HOST_FORWARDING_LOGGER.get_or_init(|| HostForwardingLogger {
        logger: host.logger,
    });

    // Per-host logger sinks are not supported by ABI V2: the callback has no host-instance
    // userdata and the SDK log facade is global to the loaded plugin image.
    if !logger_callbacks_match(logger.logger, host.logger) {
        return false;
    }

    *HOST_FORWARDING_LOGGER_INSTALLED.get_or_init(|| {
        if log::set_logger(logger).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
            true
        } else {
            false
        }
    })
}


#[cfg(test)]
mod plugin_logger_binding_tests {
    use super::{logger_callbacks_match, PluginLogger};
    use PluginAbi::AbiSlice;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FIRST_LOGGER_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SECOND_LOGGER_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn first_logger(level: u8, _message: AbiSlice) {
        FIRST_LOGGER_CALLS.fetch_add(level as usize, Ordering::Relaxed);
    }

    unsafe extern "C" fn second_logger(level: u8, _message: AbiSlice) {
        SECOND_LOGGER_CALLS.fetch_add(level as usize + 1, Ordering::Relaxed);
    }

    #[test]
    fn same_host_callback_can_be_shared_by_multiple_host_instances() {
        let callback = PluginLogger { emit: first_logger };
        assert!(logger_callbacks_match(callback, callback));
    }

    #[test]
    fn different_host_callbacks_are_not_silently_aliased() {
        assert!(!logger_callbacks_match(
            PluginLogger { emit: first_logger },
            PluginLogger { emit: second_logger },
        ));
    }
}

fn logger_callbacks_match(left: PluginLogger, right: PluginLogger) -> bool {
    std::ptr::fn_addr_eq(left.emit, right.emit)
}

tokio::task_local! {
    /// Correlation inherited by asynchronous work inside a DataSource plugin. This is separate
    /// from the thread-local scope because Tokio may poll a task on different worker threads.
    static ASYNC_REQUEST_CORRELATION_ID: Uuid;
}

thread_local! {
    static ACTIVE_REQUEST_CORRELATION_ID: RefCell<Option<Uuid>> = const {
        RefCell::new(None)
    };

    static ACTIVE_DATABASE_EXECUTOR: RefCell<Option<PluginDatabaseCapability>> = const {
        RefCell::new(None)
    };

    static ACTIVE_PLUGIN_CANCELLATION: RefCell<Option<PluginCancellation>> = const {
        RefCell::new(None)
    };
}

struct RequestCorrelationScope {
    previous: Option<Uuid>,
}

impl Drop for RequestCorrelationScope {
    fn drop(&mut self) {
        ACTIVE_REQUEST_CORRELATION_ID.with(|slot| {
            let _ = slot.replace(self.previous.take());
        });
    }
}

/// Establishes a synchronous request-correlation scope for plugin callbacks and log records.
pub fn with_request_correlation_id<T>(
    request_id: Option<Uuid>,
    operation: impl FnOnce() -> T
) -> T {
    let previous = ACTIVE_REQUEST_CORRELATION_ID.with(|slot| slot.replace(request_id));
    let _scope = RequestCorrelationScope { previous };
    operation()
}

/// Establishes a Tokio task-local correlation scope for async work executed by a plugin.
pub async fn with_request_correlation_id_async<F>(
    request_id: Option<Uuid>,
    future: F
) -> F::Output
where
    F: Future
{
    match request_id {
        Some(request_id) => ASYNC_REQUEST_CORRELATION_ID.scope(request_id, future).await,
        None => future.await,
    }
}

/// Returns the current request ID from either the synchronous callback scope or async task scope.
pub fn current_request_correlation_id() -> Option<Uuid> {
    ACTIVE_REQUEST_CORRELATION_ID.with(|slot| *slot.borrow()).or_else(||
        ASYNC_REQUEST_CORRELATION_ID.try_with(|request_id| *request_id).ok()
    )
}

struct PluginCancellationScope {
    previous: Option<PluginCancellation>,
}

impl Drop for PluginCancellationScope {
    fn drop(&mut self) {
        ACTIVE_PLUGIN_CANCELLATION.with(|slot| {
            let _ = slot.replace(self.previous.take());
        });
    }
}

pub fn with_plugin_cancellation<T>(
    cancellation: PluginCancellation,
    operation: impl FnOnce() -> T
) -> T {
    let previous = ACTIVE_PLUGIN_CANCELLATION.with(|slot| slot.replace(Some(cancellation)));
    let _scope = PluginCancellationScope { previous };
    operation()
}

pub fn current_plugin_cancellation() -> Option<PluginCancellation> {
    ACTIVE_PLUGIN_CANCELLATION.with(|slot| slot.borrow().as_ref().copied())
}

pub struct DatabaseExecutorScope {
    pub previous: Option<PluginDatabaseCapability>,
}

impl Drop for DatabaseExecutorScope {
    fn drop(&mut self) {
        ACTIVE_DATABASE_EXECUTOR.with(|slot| {
            let _ = slot.replace(self.previous.take());
        });
    }
}

pub fn with_database_executor<T>(
    executor: Option<PluginDatabaseCapability>,
    operation: impl FnOnce() -> T
) -> T {
    let previous = ACTIVE_DATABASE_EXECUTOR.with(|slot| slot.replace(executor));
    let _scope = DatabaseExecutorScope { previous };
    operation()
}

pub fn database_executor() -> Option<PluginDatabaseCapability> {
    ACTIVE_DATABASE_EXECUTOR.with(|slot| slot.borrow().as_ref().copied())
}

pub unsafe extern "C" fn never_cancelled(_context: *const std::ffi::c_void) -> bool {
    false
}

pub fn execute_database(request: DatabaseRequest) -> Result<DatabaseResponse, DatabaseError> {
    let Some(capability) = database_executor() else {
        return Err(DatabaseError::unsupported("plugin host does not expose database execution"));
    };

    let capability_request = PluginDatabaseCapabilityRequest {
        request_id: current_request_correlation_id(),
        request,
    };
    let request_bytes = serde_json
        ::to_vec(&capability_request)
        .map_err(|error|
            DatabaseError::new(
                DatabaseContracts::DatabaseErrorKind::InvalidRequest,
                error.to_string()
            )
        )?;
    let mut response = AbiBuffer::EMPTY;
    let cancellation = current_plugin_cancellation().unwrap_or_else(
        PluginCancellation::uncancelled
    );
    if cancellation.is_cancelled() {
        return Err(
            DatabaseError::new(
                DatabaseContracts::DatabaseErrorKind::Query,
                "database request cancelled"
            )
        );
    }

    let status = unsafe {
        (capability.execute)(
            AbiSlice::from_bytes(&request_bytes),
            cancellation.as_abi(),
            &mut response
        )
    };

    if status != PluginAbi::PLUGIN_STATUS_OK {
        if !response.ptr.is_null() {
            unsafe {
                (capability.free)(response);
            }
        }
        return Err(
            DatabaseError::new(DatabaseContracts::DatabaseErrorKind::Query, if
                status == PluginAbi::PLUGIN_STATUS_CANCELLED
            {
                "host database capability cancelled".to_owned()
            } else {
                format!("host database capability failed with ABI status {status}")
            })
        );
    }

    let bytes = unsafe { response.to_vec() };
    unsafe {
        (capability.free)(response);
    }
    let bytes = bytes.ok_or_else(||
        DatabaseError::new(
            DatabaseContracts::DatabaseErrorKind::Decode,
            "host database capability returned an invalid response buffer"
        )
    )?;

    serde_json
        ::from_slice::<Result<DatabaseResponse, DatabaseError>>(&bytes)
        .map_err(|error|
            DatabaseError::new(
                DatabaseContracts::DatabaseErrorKind::Decode,
                format!("failed to decode host database capability response: {error}")
            )
        )?
}

pub fn execute_database_query(
    request: DatabaseRequest,
    operation: &str
) -> Result<DatabaseContracts::ResultSet, String> {
    match execute_database(request).map_err(|error| error.to_string())? {
        DatabaseResponse::Query(result_set) => Ok(result_set),
        DatabaseResponse::Execute(_) => {
            Err(format!("database host returned an execution result for {operation}"))
        }
    }
}

pub fn execute_database_statement(request: DatabaseRequest, operation: &str) -> Result<(), String> {
    execute_database_statement_result(request, operation).map(|_| ())
}

pub fn execute_database_statement_result(
    request: DatabaseRequest,
    operation: &str
) -> Result<DatabaseContracts::ExecutionResult, String> {
    match execute_database(request).map_err(|error| error.to_string())? {
        DatabaseResponse::Execute(result) => Ok(result),
        DatabaseResponse::Query(_) => {
            Err(format!("database host returned a query result for {operation}"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginKind {
    Domain,
    DataSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PluginHttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl PluginHttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    pub fn as_openapi_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Post => "post",
            Self::Put => "put",
            Self::Patch => "patch",
            Self::Delete => "delete",
        }
    }
}

impl fmt::Display for PluginHttpMethod {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginQueryParameterDescriptor {
    pub name: String,
    pub required: bool,
    pub description: Option<String>,
    pub example: Option<String>,
    pub multiline: bool,
}

impl PluginQueryParameterDescriptor {
    pub fn required(name: impl Into<String>) -> Self {
        Self::new(name, true)
    }

    pub fn optional(name: impl Into<String>) -> Self {
        Self::new(name, false)
    }

    pub fn new(name: impl Into<String>, required: bool) -> Self {
        Self {
            name: name.into(),
            required,
            description: None,
            example: None,
            multiline: false,
        }
    }

    pub fn documented(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn example(mut self, example: impl Into<String>) -> Self {
        self.example = Some(example.into());
        self
    }

    pub fn multiline(mut self) -> Self {
        self.multiline = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginRequestBodyDescriptor {
    pub description: Option<String>,
    pub example: Option<Value>,
}

impl PluginRequestBodyDescriptor {
    pub fn documented(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn example(mut self, example: Value) -> Self {
        self.example = Some(example);
        self
    }
}

pub fn get(
    tag: &str,
    id: &str,
    path: &str,
    summary: &str,
    descr: Option<&str>,
    query_required: bool
) -> PluginEndpointDescriptor {
    let mut endpoint = PluginEndpointDescriptor::get(id, path).documented(tag, summary, descr);

    if let Some(query_description) = descr {
        let parameter = if query_required {
            PluginQueryParameterDescriptor::required("query")
        } else {
            PluginQueryParameterDescriptor::optional("query")
        };

        endpoint = endpoint.query_parameter(parameter.documented(query_description).multiline());
    }

    endpoint
}

pub fn post(
    tag: &str,
    id: &str,
    path: &str,
    summary: &str,
    descr: Option<&str>
) -> PluginEndpointDescriptor {
    PluginEndpointDescriptor::post(id, path)
        .json_body(JSON_BODY_LIMIT)
        .documented(tag, summary, descr)
}

/// Describes the authorization requirement for an individual plugin endpoint.
///
/// Authentication is always required by the dynamic API runtime. `AuthenticatedOnly` means
/// that a valid backend session is sufficient and no additional UMA permission check is made.
/// `PermissionChecked` checks the resource and scope without a process claim. `ProcessScoped`
/// and `TemplateScoped` add process-specific UMA claims based on the endpoint query parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PluginEndpointAuthorization {
    /// A valid authenticated backend session is sufficient; skip the additional UMA check.
    AuthenticatedOnly,
    /// Require the normal resource/scope-based authorization check without an additional
    /// process claim.
    #[default]
    PermissionChecked,
    /// Require UMA permission and include the process ID from the endpoint's `pid` query
    /// parameter.
    ProcessScoped,
    /// Require UMA permission and include a template/process claim derived from `template`
    /// and `pid`.
    TemplateScoped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointDescriptor {
    pub id: String,
    pub method: PluginHttpMethod,
    pub path: String,
    /// Authorization requirement for this endpoint. Missing fields in legacy manifests retain
    /// the conservative `PermissionChecked` behavior.
    #[serde(default)]
    pub authorization: PluginEndpointAuthorization,
    pub consumes: Option<String>,
    pub produces: String,
    pub max_body_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<PluginRequestBodyDescriptor>,
    #[serde(default)]
    pub query_parameters: Vec<PluginQueryParameterDescriptor>,
    pub tag: Option<String>,
    pub summary: Option<String>,
    pub description: Option<String>,
}

impl PluginEndpointDescriptor {
    pub fn get(id: impl Into<String>, path: impl Into<String>) -> Self {
        Self::new(id, PluginHttpMethod::Get, path)
    }

    pub fn post(id: impl Into<String>, path: impl Into<String>) -> Self {
        Self::new(id, PluginHttpMethod::Post, path)
    }

    pub fn redirect(id: impl Into<String>, path: impl Into<String>) -> Self {
        let mut endpoint = Self::get(id, path);
        endpoint.produces = "text/plain; charset=utf-8".to_owned();
        endpoint
    }

    fn new(id: impl Into<String>, method: PluginHttpMethod, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            method,
            path: path.into(),
            authorization: PluginEndpointAuthorization::PermissionChecked,
            consumes: None,
            produces: "application/json".to_owned(),
            max_body_bytes: None,
            request_body: None,
            query_parameters: Vec::new(),
            tag: None,
            summary: None,
            description: None,
        }
    }

    /// Declares that a valid authenticated session is sufficient for this endpoint.
    ///
    /// The backend still validates the session and user identity; only the additional UMA
    /// permission check is skipped.
    pub fn authenticated_only(mut self) -> Self {
        self.authorization = PluginEndpointAuthorization::AuthenticatedOnly;
        self
    }

    /// Declares that UMA authorization must include the process ID supplied through `pid`.
    pub fn process_scoped(mut self) -> Self {
        self.authorization = PluginEndpointAuthorization::ProcessScoped;
        self
    }

    /// Declares that UMA authorization must include a template/process claim.
    /// When `template=true`, `pid` identifies the template; otherwise it identifies a process
    /// value whose owning process is resolved by the backend before the claim is created.
    pub fn template_scoped(mut self) -> Self {
        self.authorization = PluginEndpointAuthorization::TemplateScoped;
        self
    }

    pub fn json_body(mut self, max_body_bytes: u64) -> Self {
        self.consumes = Some("application/json".to_owned());
        self.max_body_bytes = Some(max_body_bytes);
        self
    }

    pub fn request_body_description(mut self, description: impl Into<String>) -> Self {
        self.request_body.get_or_insert_with(PluginRequestBodyDescriptor::default).description =
            Some(description.into());
        self
    }

    pub fn request_body_example(mut self, example: Value) -> Self {
        self.request_body.get_or_insert_with(PluginRequestBodyDescriptor::default).example =
            Some(example);
        self
    }

    pub fn query_parameter(mut self, parameter: PluginQueryParameterDescriptor) -> Self {
        self.query_parameters.push(parameter);
        self
    }

    pub fn documented(
        mut self,
        tag: impl Into<String>,
        summary: impl Into<String>,
        descr: Option<impl Into<String>>
    ) -> Self {
        self.tag = Some(tag.into());
        self.summary = Some(summary.into());
        self.description = descr.map(|d| d.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub contract_version: u32,
    pub name: String,
    pub version: String,
    pub kind: PluginKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub endpoints: Vec<PluginEndpointDescriptor>,
}

impl PluginManifest {
    pub fn new(name: impl Into<String>, version: impl Into<String>, kind: PluginKind) -> Self {
        Self {
            contract_version: PLUGIN_CONTRACT_VERSION,
            name: name.into(),
            version: version.into(),
            kind,
            description: None,
            endpoints: Vec::new(),
        }
    }

    /// Sets the optional plain-text summary shown for this plugin in API documentation.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn without_api(name: impl Into<String>) -> Self {
        Self::new(name, "unknown", PluginKind::Domain)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPrincipal {
    pub user_id: String,
    pub username: String,
    pub given_name: String,
    pub family_name: String,
    pub groups: Vec<String>,
    pub session_id: String,
}

/// Sanitized session context sent to loaded plugins when a backend session is
/// discarded.
///
/// The value is an opaque digest created by `UserApi`; it is the same value
/// exposed to dynamic endpoints through [`PluginPrincipal::session_id`]. The
/// raw session cookie, JWTs and identity-provider tokens never cross the plugin
/// boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSessionContext {
    pub session_id: String,
}

impl PluginSessionContext {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
        }
    }
}

/// Error returned by a plugin lifecycle callback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLifecycleError {
    pub code: String,
    pub message: String,
}

impl PluginLifecycleError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PluginLifecycleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PluginLifecycleError {}

/// Compact JSON wire adapter for HTTP body bytes inside the plugin ABI envelope.
///
/// `serde_json` serializes an ordinary `Vec<u8>` as a JSON array of numbers. That is wasteful
/// for JSON response bodies because the whole envelope crosses the dynamic-library boundary.
/// Valid UTF-8 bodies are therefore represented as JSON strings; non-UTF-8 bodies retain the
/// numeric-array representation. Deserialization accepts both forms so old captured fixtures
/// and explicitly numeric payloads remain readable.
mod plugin_body_serde {
    use serde::{ de::{ SeqAccess, Visitor }, Deserializer, Serializer };
    use std::fmt;

    pub fn serialize<S>(body: &Vec<u8>, serializer: S) -> Result<S::Ok, S::Error>
        where S: Serializer
    {
        match std::str::from_utf8(body) {
            Ok(text) => serializer.serialize_str(text),
            Err(_) => serializer.serialize_bytes(body),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
        where D: Deserializer<'de>
    {
        struct BodyVisitor;

        impl<'de> Visitor<'de> for BodyVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a UTF-8 body string or an array of byte values")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> where E: serde::de::Error {
                Ok(value.as_bytes().to_vec())
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
                where E: serde::de::Error
            {
                Ok(value.into_bytes())
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
                where A: SeqAccess<'de>
            {
                let mut body = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(byte) = sequence.next_element::<u8>()? {
                    body.push(byte);
                }
                Ok(body)
            }
        }

        deserializer.deserialize_any(BodyVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointRequest {
    /// Server-generated UUID v4 assigned by the HTTP request lifecycle.
    /// `None` is retained for non-HTTP/test-host invocations and older serialized callers.
    #[serde(default)]
    pub request_id: Option<Uuid>,
    pub endpoint_id: String,
    pub method: PluginHttpMethod,
    pub raw_path: String,
    pub base_path: String,
    pub raw_query: Option<String>,
    pub content_type: Option<String>,
    #[serde(with = "plugin_body_serde")]
    pub body: Vec<u8>,
    pub principal: PluginPrincipal,
}

/// Metadata adapter for database capability calls. Serialization keeps the original
/// `DatabaseRequest` object at the top level and adds only an optional `request_id` field;
/// the request ID remains outside the domain-neutral SQL contract.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginDatabaseCapabilityRequest {
    pub request_id: Option<Uuid>,
    pub request: DatabaseRequest,
}

// Keep the database request's existing wire representation intact: `request_id` is an
// additional top-level field rather than a nested envelope. Older DataSource plugins deserialize
// `DatabaseRequest` directly and ignore unknown fields, so they continue to accept this payload.
impl Serialize for PluginDatabaseCapabilityRequest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let mut value = serde_json::to_value(&self.request)
            .map_err(serde::ser::Error::custom)?;
        let object = value.as_object_mut().ok_or_else(|| {
            serde::ser::Error::custom("database request must serialize to a JSON object")
        })?;
        if let Some(request_id) = self.request_id {
            object.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_string())
            );
        }
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PluginDatabaseCapabilityRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        let mut value = Value::deserialize(deserializer)?;
        let object = value.as_object_mut().ok_or_else(|| {
            <D::Error as serde::de::Error>::custom("database capability request must be a JSON object")
        })?;
        let request_id: Option<Uuid> = match object.remove("request_id") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value(value).map_err(serde::de::Error::custom)?
            ),
        };
        let request = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self { request_id, request })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHeader {
    pub name: String,
    pub value: String,
}

/// HTTP response from a plugin endpoint. Use JSON with status 200 for successful
/// reads and explicit result payloads; use [`PluginEndpointResponse::no_content`]
/// for successful commands that have no response representation. Failures must
/// be returned as `PluginEndpointError`, not encoded in a success body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<PluginHeader>,
    #[serde(with = "plugin_body_serde")]
    pub body: Vec<u8>,
}

impl PluginEndpointResponse {
    pub fn json<T: Serialize>(status: u16, value: &T) -> Result<Self, PluginEndpointError> {
        let body = serde_json
            ::to_vec(value)
            .map_err(|error| {
                PluginEndpointError::internal(
                    "plugin_response_serialization_failed",
                    "The plugin response could not be serialized",
                    error.to_string()
                )
            })?;

        Ok(Self {
            status,
            content_type: "application/json".to_owned(),
            headers: Vec::new(),
            body,
        })
    }

    /// A successful command with no response representation.
    ///
    /// Mutation endpoints should use this instead of returning `200` with a JSON
    /// `null` sentinel. Since there is no representation, the HTTP layer omits
    /// the Content-Type header and body for the 204 response.
    pub fn no_content() -> Self {
        Self {
            status: 204,
            content_type: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn redirect(location: impl Into<String>) -> Self {
        Self {
            status: 303,
            content_type: "text/plain; charset=utf-8".to_owned(),
            headers: vec![PluginHeader {
                name: "Location".to_owned(),
                value: location.into(),
            }],
            body: Vec::new(),
        }
    }
}

/// Stable status and code used when either API admission or PluginHost rejects saturated work.
pub const PLUGIN_OVERLOADED_CODE: &str = "plugin_overloaded";
pub const PLUGIN_OVERLOADED_USER_MESSAGE: &str = "The plugin dispatcher is at capacity";

/// Visual severity used by a frontend when presenting a plugin endpoint error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginEndpointDisplaySeverity {
    Info,
    Warning,
    Error,
}

/// Describes the frontend display behavior for a plugin endpoint error.
///
/// The values distinguish transient, dismissable, and permanent presentation modes. The frontend
/// owns the concrete popup behavior and any timeout duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginEndpointDisplayBehavior {
    Transient = 0x2,
    Dismissable = 0x4,
    Permanent = 0x8,
}

/// Optional presentation guidance attached to a plugin endpoint error.
///
/// This is a semantic hint only. The frontend remains responsible for colors,
/// icons, popup implementation, interaction behavior, and any timeout duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointDisplayHandling {
    pub severity: PluginEndpointDisplaySeverity,
    pub behavior: PluginEndpointDisplayBehavior,
}

/// Standard error envelope for every dynamic plugin endpoint.
///
/// Plugin handlers must return this error through `Result::Err` so the dynamic
/// API layer can preserve its HTTP status and serialize one consistent error
/// shape. Do not represent operation failures as successful JSON bodies (for
/// example `200` plus `null` or an error object).
///
/// `display_handling` is optional frontend guidance. When omitted, the frontend
/// applies its default error presentation policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointError {
    pub status: u16,
    pub code: String,
    pub user_message: String,
    pub detailed_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_handling: Option<PluginEndpointDisplayHandling>,
}

impl PluginEndpointError {
    pub fn bad_request(
        code: impl Into<String>,
        user_message: impl Into<String>,
        detailed_message: impl Into<String>
    ) -> Self {
        Self::new(400, code, user_message, Some(detailed_message.into()))
    }

    pub fn not_found(
        code: impl Into<String>,
        user_message: impl Into<String>,
        detailed_message: impl Into<String>
    ) -> Self {
        Self::new(404, code, user_message, Some(detailed_message.into()))
    }

    pub fn internal(
        code: impl Into<String>,
        user_message: impl Into<String>,
        detailed_message: impl Into<String>
    ) -> Self {
        Self::new(500, code, user_message, Some(detailed_message.into()))
    }

    pub fn not_supported(endpoint_id: &str) -> Self {
        Self::new(
            404,
            "plugin_endpoint_not_supported",
            "The plugin endpoint is not supported",
            Some(format!("Unknown endpoint id '{endpoint_id}'"))
        )
    }

    pub fn new(
        status: u16,
        code: impl Into<String>,
        user_message: impl Into<String>,
        detailed_message: Option<String>
    ) -> Self {
        Self {
            status,
            code: code.into(),
            user_message: user_message.into(),
            detailed_message,
            display_handling: None,
        }
    }

    /// Adds optional frontend presentation guidance to this endpoint error.
    pub fn with_display_handling(
        mut self,
        display_handling: PluginEndpointDisplayHandling
    ) -> Self {
        self.display_handling = Some(display_handling);
        self
    }
}

impl fmt::Display for PluginEndpointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.detailed_message.as_deref() {
            Some(details) => write!(formatter, "{}: {}", self.user_message, details),
            None => formatter.write_str(&self.user_message),
        }
    }
}

impl std::error::Error for PluginEndpointError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEndpointBinding {
    pub plugin_name: String,
    pub endpoint: PluginEndpointDescriptor,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCatalog {
    pub plugins: BTreeMap<String, PluginManifest>,
    pub endpoints: Vec<PluginEndpointBinding>,
}

impl PluginCatalog {
    pub fn from_manifests<I>(manifests: I) -> Result<Self, PluginCatalogError>
        where I: IntoIterator<Item = PluginManifest>
    {
        let mut catalog = Self::default();
        let mut route_owners: BTreeMap<(PluginHttpMethod, String), String> = BTreeMap::new();

        for manifest in manifests {
            validate_manifest(&manifest)?;
            let normalized_plugin_name = normalize_identifier(&manifest.name);

            if
                let Some(existing) = catalog.plugins
                    .keys()
                    .find(|name| { normalize_identifier(name) == normalized_plugin_name })
            {
                return Err(PluginCatalogError::DuplicatePlugin {
                    plugin: manifest.name,
                    existing: existing.clone(),
                });
            }

            let mut endpoint_ids = BTreeSet::new();
            for endpoint in &manifest.endpoints {
                validate_endpoint(&manifest.name, endpoint)?;
                let endpoint_id = normalize_identifier(&endpoint.id);
                if !endpoint_ids.insert(endpoint_id) {
                    return Err(PluginCatalogError::DuplicateEndpointId {
                        plugin: manifest.name.clone(),
                        endpoint_id: endpoint.id.clone(),
                    });
                }

                let normalized_path = normalize_plugin_path(&endpoint.path)?;
                if is_reserved_route(&normalized_path) {
                    return Err(PluginCatalogError::ReservedRoute {
                        plugin: manifest.name.clone(),
                        method: endpoint.method,
                        path: endpoint.path.clone(),
                    });
                }

                let route_key = (endpoint.method, normalized_path);
                if let Some(existing_plugin) = route_owners.get(&route_key) {
                    return Err(PluginCatalogError::DuplicateRoute {
                        method: endpoint.method,
                        path: endpoint.path.clone(),
                        existing_plugin: existing_plugin.clone(),
                        plugin: manifest.name.clone(),
                    });
                }

                route_owners.insert(route_key, manifest.name.clone());
                catalog.endpoints.push(PluginEndpointBinding {
                    plugin_name: manifest.name.clone(),
                    endpoint: endpoint.clone(),
                });
            }

            catalog.plugins.insert(manifest.name.clone(), manifest);
        }

        catalog.endpoints.sort_by(|left, right| {
            left.endpoint.path
                .cmp(&right.endpoint.path)
                .then(left.endpoint.method.cmp(&right.endpoint.method))
                .then(left.plugin_name.cmp(&right.plugin_name))
        });

        Ok(catalog)
    }

    /// Resolves the plugin owning a REST endpoint by its externally visible HTTP contract.
    ///
    /// The plugin name is deliberately not part of the lookup key. This is the important
    /// boundary that keeps callers independent from concrete plugin names: the catalog owns
    /// the mapping from `(method, path)` to the plugin that implements it.
    pub fn plugin_for_endpoint(&self, method: PluginHttpMethod, path: &str) -> Option<&str> {
        let normalized_path = normalize_plugin_path(path).ok()?;
        self.endpoints
            .iter()
            .find_map(|binding| {
                (
                    binding.endpoint.method == method &&
                    normalize_plugin_path(&binding.endpoint.path).ok().as_deref() ==
                        Some(normalized_path.as_str())
                ).then_some(binding.plugin_name.as_str())
            })
    }

    /// Returns the catalog binding for an HTTP endpoint.
    pub fn endpoint_binding(
        &self,
        method: PluginHttpMethod,
        path: &str
    ) -> Option<&PluginEndpointBinding> {
        let normalized_path = normalize_plugin_path(path).ok()?;
        self.endpoints
            .iter()
            .find(|binding| {
                binding.endpoint.method == method &&
                    normalize_plugin_path(&binding.endpoint.path).ok().as_deref() ==
                        Some(normalized_path.as_str())
            })
    }

    pub fn endpoint_count(&self) -> usize {
        self.endpoints.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginCatalogError {
    UnsupportedContractVersion {
        plugin: String,
        found: u32,
        expected: u32,
    },
    InvalidPluginName,
    InvalidPluginVersion {
        plugin: String,
    },
    InvalidPluginDescription {
        plugin: String,
        reason: String,
    },
    UnsupportedEndpointAuthorization {
        plugin: String,
        endpoint_id: String,
        found_contract_version: u32,
        required_contract_version: u32,
    },
    DuplicatePlugin {
        plugin: String,
        existing: String,
    },
    InvalidEndpointPath {
        path: String,
        reason: String,
    },
    InvalidEndpointId {
        plugin: String,
        endpoint_id: String,
    },
    InvalidEndpointMediaType {
        plugin: String,
        endpoint_id: String,
        field: &'static str,
        value: String,
    },
    InvalidEndpointBodyContract {
        plugin: String,
        endpoint_id: String,
        reason: String,
    },
    InvalidEndpointQueryParameter {
        plugin: String,
        endpoint_id: String,
        parameter: String,
        reason: String,
    },
    DuplicateEndpointQueryParameter {
        plugin: String,
        endpoint_id: String,
        parameter: String,
    },
    DuplicateEndpointId {
        plugin: String,
        endpoint_id: String,
    },
    DuplicateRoute {
        method: PluginHttpMethod,
        path: String,
        existing_plugin: String,
        plugin: String,
    },
    ReservedRoute {
        plugin: String,
        method: PluginHttpMethod,
        path: String,
    },
}

impl fmt::Display for PluginCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedContractVersion { plugin, found, expected } =>
                write!(
                    formatter,
                    "plugin '{plugin}' uses contract version {found}, supported range is {MIN_SUPPORTED_PLUGIN_CONTRACT_VERSION}..={expected}"
                ),
            Self::InvalidPluginName => formatter.write_str("plugin name must not be empty"),
            Self::InvalidPluginVersion { plugin } => {
                write!(formatter, "plugin '{plugin}' has no version")
            }
            Self::InvalidPluginDescription { plugin, reason } => {
                write!(formatter, "plugin '{plugin}' has an invalid description: {reason}")
            }
            Self::UnsupportedEndpointAuthorization {
                plugin,
                endpoint_id,
                found_contract_version,
                required_contract_version,
            } => write!(
                formatter,
                "plugin '{plugin}' endpoint '{endpoint_id}' declares authorization metadata requiring contract version {required_contract_version}, but uses version {found_contract_version}"
            ),
            Self::DuplicatePlugin { plugin, existing } =>
                write!(
                    formatter,
                    "plugin name '{plugin}' conflicts with already loaded plugin '{existing}'"
                ),
            Self::InvalidEndpointPath { path, reason } => {
                write!(formatter, "invalid plugin endpoint path '{path}': {reason}")
            }
            Self::InvalidEndpointId { plugin, endpoint_id } =>
                write!(formatter, "plugin '{plugin}' exports invalid endpoint id '{endpoint_id}'"),
            Self::InvalidEndpointMediaType { plugin, endpoint_id, field, value } =>
                write!(
                    formatter,
                    "plugin '{plugin}' endpoint '{endpoint_id}' has invalid {field} media type '{value}'"
                ),
            Self::InvalidEndpointBodyContract { plugin, endpoint_id, reason } =>
                write!(
                    formatter,
                    "plugin '{plugin}' endpoint '{endpoint_id}' has an invalid body contract: {reason}"
                ),
            Self::InvalidEndpointQueryParameter { plugin, endpoint_id, parameter, reason } =>
                write!(
                    formatter,
                    "plugin '{plugin}' endpoint '{endpoint_id}' has invalid query parameter '{parameter}': {reason}"
                ),
            Self::DuplicateEndpointQueryParameter { plugin, endpoint_id, parameter } =>
                write!(
                    formatter,
                    "plugin '{plugin}' endpoint '{endpoint_id}' declares query parameter '{parameter}' more than once"
                ),
            Self::DuplicateEndpointId { plugin, endpoint_id } =>
                write!(
                    formatter,
                    "plugin '{plugin}' exports endpoint id '{endpoint_id}' more than once"
                ),
            Self::DuplicateRoute { method, path, existing_plugin, plugin } =>
                write!(
                    formatter,
                    "route {method} {path} is exported by both '{existing_plugin}' and '{plugin}'"
                ),
            Self::ReservedRoute { plugin, method, path } =>
                write!(
                    formatter,
                    "plugin '{plugin}' attempts to export reserved route {method} {path}"
                ),
        }
    }
}

impl std::error::Error for PluginCatalogError {}

fn validate_manifest(manifest: &PluginManifest) -> Result<(), PluginCatalogError> {
    if !(MIN_SUPPORTED_PLUGIN_CONTRACT_VERSION..=PLUGIN_CONTRACT_VERSION)
        .contains(&manifest.contract_version)
    {
        return Err(PluginCatalogError::UnsupportedContractVersion {
            plugin: manifest.name.clone(),
            found: manifest.contract_version,
            expected: PLUGIN_CONTRACT_VERSION,
        });
    }

    if !is_valid_identifier(&manifest.name) {
        return Err(PluginCatalogError::InvalidPluginName);
    }

    if manifest.version.trim().is_empty() {
        return Err(PluginCatalogError::InvalidPluginVersion {
            plugin: manifest.name.clone(),
        });
    }

    if manifest.contract_version < 9 && manifest.description.is_some() {
        return Err(PluginCatalogError::InvalidPluginDescription {
            plugin: manifest.name.clone(),
            reason: "description requires manifest contract version 9".to_owned(),
        });
    }

    for endpoint in &manifest.endpoints {
        let required_contract_version = match endpoint.authorization {
            PluginEndpointAuthorization::PermissionChecked => None,
            PluginEndpointAuthorization::AuthenticatedOnly =>
                Some(PLUGIN_ENDPOINT_AUTHORIZATION_CONTRACT_VERSION),
            PluginEndpointAuthorization::ProcessScoped |
            PluginEndpointAuthorization::TemplateScoped =>
                Some(PLUGIN_ENDPOINT_SCOPED_AUTHORIZATION_CONTRACT_VERSION),
        };
        if let Some(required_contract_version) = required_contract_version {
            if manifest.contract_version < required_contract_version {
                return Err(PluginCatalogError::UnsupportedEndpointAuthorization {
                    plugin: manifest.name.clone(),
                    endpoint_id: endpoint.id.clone(),
                    found_contract_version: manifest.contract_version,
                    required_contract_version,
                });
            }
        }
    }

    if let Some(description) = manifest.description.as_deref() {
        let trimmed = description.trim();
        if trimmed.is_empty() {
            return Err(PluginCatalogError::InvalidPluginDescription {
                plugin: manifest.name.clone(),
                reason: "description must not be empty".to_owned(),
            });
        }
        if trimmed.chars().count() > MAX_PLUGIN_DESCRIPTION_CHARS {
            return Err(PluginCatalogError::InvalidPluginDescription {
                plugin: manifest.name.clone(),
                reason: format!(
                    "description must not exceed {MAX_PLUGIN_DESCRIPTION_CHARS} characters"
                ),
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(PluginCatalogError::InvalidPluginDescription {
                plugin: manifest.name.clone(),
                reason: "description must be single-line plain text".to_owned(),
            });
        }
    }

    Ok(())
}

fn validate_endpoint(
    plugin_name: &str,
    endpoint: &PluginEndpointDescriptor
) -> Result<(), PluginCatalogError> {
    if !is_valid_identifier(&endpoint.id) {
        return Err(PluginCatalogError::InvalidEndpointId {
            plugin: plugin_name.to_owned(),
            endpoint_id: endpoint.id.clone(),
        });
    }

    validate_media_type(plugin_name, endpoint, "produces", &endpoint.produces)?;
    if let Some(consumes) = endpoint.consumes.as_deref() {
        validate_media_type(plugin_name, endpoint, "consumes", consumes)?;
    }

    match (endpoint.consumes.as_ref(), endpoint.max_body_bytes) {
        (None, None) => {}
        (Some(_), Some(limit)) if (1..=MAX_PLUGIN_REQUEST_BODY_BYTES).contains(&limit) => {}
        (Some(_), Some(limit)) => {
            return Err(PluginCatalogError::InvalidEndpointBodyContract {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                reason: format!(
                    "body limit {limit} must be between 1 and {MAX_PLUGIN_REQUEST_BODY_BYTES} bytes"
                ),
            });
        }
        (Some(_), None) => {
            return Err(PluginCatalogError::InvalidEndpointBodyContract {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                reason: "a consumed media type requires a finite body limit".to_owned(),
            });
        }
        (None, Some(_)) => {
            return Err(PluginCatalogError::InvalidEndpointBodyContract {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                reason: "a body limit requires a consumed media type".to_owned(),
            });
        }
    }

    if
        matches!(endpoint.method, PluginHttpMethod::Get | PluginHttpMethod::Delete) &&
        endpoint.max_body_bytes.is_some()
    {
        return Err(PluginCatalogError::InvalidEndpointBodyContract {
            plugin: plugin_name.to_owned(),
            endpoint_id: endpoint.id.clone(),
            reason: format!("{} endpoints must not declare a request body", endpoint.method),
        });
    }

    if let Some(request_body) = endpoint.request_body.as_ref() {
        if endpoint.consumes.is_none() || endpoint.max_body_bytes.is_none() {
            return Err(PluginCatalogError::InvalidEndpointBodyContract {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                reason: "request-body documentation requires a consumed media type and a finite body limit".to_owned(),
            });
        }

        if
            request_body.description
                .as_ref()
                .is_some_and(|description| description.trim().is_empty())
        {
            return Err(PluginCatalogError::InvalidEndpointBodyContract {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                reason: "request-body description must not be empty".to_owned(),
            });
        }

        if let Some(example) = request_body.example.as_ref() {
            if example.is_null() {
                return Err(PluginCatalogError::InvalidEndpointBodyContract {
                    plugin: plugin_name.to_owned(),
                    endpoint_id: endpoint.id.clone(),
                    reason: "request-body example must not be null".to_owned(),
                });
            }

            let serialized_size = serde_json
                ::to_vec(example)
                .map(|value| value.len())
                .unwrap_or(usize::MAX);
            if serialized_size > MAX_PLUGIN_OPENAPI_EXAMPLE_BYTES {
                return Err(PluginCatalogError::InvalidEndpointBodyContract {
                    plugin: plugin_name.to_owned(),
                    endpoint_id: endpoint.id.clone(),
                    reason: format!(
                        "request-body example is {serialized_size} bytes; the maximum is {MAX_PLUGIN_OPENAPI_EXAMPLE_BYTES} bytes"
                    ),
                });
            }
        }
    }

    let mut query_parameter_names = BTreeSet::new();
    for parameter in &endpoint.query_parameters {
        validate_query_parameter(plugin_name, endpoint, parameter)?;

        let normalized_name = normalize_identifier(&parameter.name);
        if !query_parameter_names.insert(normalized_name) {
            return Err(PluginCatalogError::DuplicateEndpointQueryParameter {
                plugin: plugin_name.to_owned(),
                endpoint_id: endpoint.id.clone(),
                parameter: parameter.name.clone(),
            });
        }
    }

    Ok(())
}

fn validate_query_parameter(
    plugin_name: &str,
    endpoint: &PluginEndpointDescriptor,
    parameter: &PluginQueryParameterDescriptor
) -> Result<(), PluginCatalogError> {
    let name = parameter.name.trim();
    let valid_name =
        !name.is_empty() &&
        name == parameter.name &&
        name.bytes().all(|byte| {
            let isOk = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
            isOk
        });

    if !valid_name {
        return Err(PluginCatalogError::InvalidEndpointQueryParameter {
            plugin: plugin_name.to_owned(),
            endpoint_id: endpoint.id.clone(),
            parameter: parameter.name.clone(),
            reason: "name must contain only ASCII letters, digits, '-', '_' or '.'".to_owned(),
        });
    }

    Ok(())
}

fn validate_media_type(
    plugin_name: &str,
    endpoint: &PluginEndpointDescriptor,
    field: &'static str,
    value: &str
) -> Result<(), PluginCatalogError> {
    let media_type = value.split(';').next().unwrap_or_default().trim();
    let valid = media_type
        .split_once('/')
        .is_some_and(|(kind, subtype)| is_media_token(kind) && is_media_token(subtype));
    let safe = !value.contains('\r') && !value.contains('\n') && !value.trim().is_empty();

    if valid && safe {
        Ok(())
    } else {
        Err(PluginCatalogError::InvalidEndpointMediaType {
            plugin: plugin_name.to_owned(),
            endpoint_id: endpoint.id.clone(),
            field,
            value: value.to_owned(),
        })
    }
}

fn is_media_token(value: &str) -> bool {
    !value.is_empty() &&
        value
            .bytes()
            .all(|byte| {
                byte.is_ascii_alphanumeric() ||
                    matches!(byte, b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-')
            })
}

fn is_valid_identifier(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() &&
        trimmed
            .bytes()
            .all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
}

fn normalize_identifier(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

pub fn normalize_plugin_path(path: &str) -> Result<String, PluginCatalogError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return Err(PluginCatalogError::InvalidEndpointPath {
            path: path.to_owned(),
            reason: "path must start with '/'".to_owned(),
        });
    }

    if trimmed == "/" {
        return Err(PluginCatalogError::InvalidEndpointPath {
            path: path.to_owned(),
            reason: "the API root is reserved".to_owned(),
        });
    }

    if
        trimmed.contains('?') ||
        trimmed.contains('#') ||
        trimmed.contains('<') ||
        trimmed.contains('>') ||
        trimmed.contains("//") ||
        trimmed.contains('\\') ||
        trimmed.chars().any(char::is_whitespace) ||
        trimmed.chars().any(char::is_control)
    {
        return Err(PluginCatalogError::InvalidEndpointPath {
            path: path.to_owned(),
            reason: "query strings, fragments, dynamic segments, backslashes and whitespace are not allowed".to_owned(),
        });
    }

    if
        trimmed.split('/').any(|segment| {
            let is_traversal = segment == "." || segment == "..";
            is_traversal
        })
    {
        return Err(PluginCatalogError::InvalidEndpointPath {
            path: path.to_owned(),
            reason: "path traversal segments are not allowed".to_owned(),
        });
    }

    if !trimmed.bytes().all(is_static_path_byte) {
        return Err(PluginCatalogError::InvalidEndpointPath {
            path: path.to_owned(),
            reason: "path contains characters outside the supported static URI set".to_owned(),
        });
    }

    Ok(trimmed.trim_end_matches('/').to_ascii_lowercase())
}

fn is_static_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() ||
        matches!(
            byte,
            b'/' |
                b'-' |
                b'.' |
                b'_' |
                b'~' |
                b'!' |
                b'$' |
                b'&' |
                b'\'' |
                b'(' |
                b')' |
                b'*' |
                b'+' |
                b',' |
                b';' |
                b'=' |
                b':' |
                b'@'
        )
}

fn is_reserved_route(normalized_path: &str) -> bool {
    const RESERVED: &[&str] = &[
        "/login",
        "/redirect",
        "/logout",
        "/getlogout",
        "/getloginurl",
        "/getlogouturl",
        "/isauthenticated",
        "/version",
        "/plugincatalog",
        "/persistlogfromui",
        "/openapi.json",
        "/docs",
    ];

    RESERVED.contains(&normalized_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(name: &str) -> PluginManifest {
        PluginManifest::new(name, "3.0.16", PluginKind::Domain)
    }

    #[test]
    fn endpoint_response_body_uses_compact_utf8_wire_representation() {
        let response = PluginEndpointResponse::json(
            200,
            &serde_json::json!({
            "records": [{ "id": "record-1", "label": "Jörg" }]
        })
        ).expect("response body serializes");
        let expected_body = response.body.clone();
        let encoded = serde_json::to_vec(&response).expect("plugin response envelope serializes");
        let wire: Value = serde_json::from_slice(&encoded).expect("wire envelope is valid JSON");

        assert!(
            wire["body"].is_string(),
            "UTF-8 response bodies must not be encoded as byte-number arrays"
        );
        assert_eq!(wire["body"].as_str().unwrap().as_bytes(), expected_body.as_slice());

        let decoded: PluginEndpointResponse = serde_json
            ::from_slice(&encoded)
            .expect("compact plugin response envelope deserializes");
        assert_eq!(decoded.body, expected_body);
    }

    #[test]
    fn endpoint_body_deserializer_still_accepts_legacy_numeric_arrays() {
        let encoded =
            br#"{"status":200,"content_type":"application/json","headers":[],"body":[123,34,120,34,58,49,125]}"#;
        let decoded: PluginEndpointResponse = serde_json
            ::from_slice(encoded)
            .expect("legacy numeric-array body remains readable");
        assert_eq!(decoded.body, br#"{"x":1}"#);
    }

    #[test]
    fn non_utf8_endpoint_body_round_trips_as_bytes() {
        let response = PluginEndpointResponse {
            status: 200,
            content_type: "application/octet-stream".to_owned(),
            headers: Vec::new(),
            body: vec![0, 255, 1, 128],
        };
        let encoded = serde_json::to_vec(&response).expect("binary response envelope serializes");
        let decoded: PluginEndpointResponse = serde_json
            ::from_slice(&encoded)
            .expect("binary response envelope deserializes");
        assert_eq!(decoded.body, response.body);
    }

    #[test]
    fn accepts_legacy_v8_manifest_without_optional_description() {
        let json = r#"{
            "contract_version": 8,
            "name": "LegacyPlugin",
            "version": "1.0.0",
            "kind": "Domain",
            "endpoints": []
        }"#;

        let parsed: PluginManifest = serde_json::from_str(json)
            .expect("contract v8 manifest without description remains readable");
        assert_eq!(parsed.description, None);
        assert!(validate_manifest(&parsed).is_ok());
        assert!(PluginCatalog::from_manifests([parsed]).is_ok());
    }

    #[test]
    fn manifest_description_is_optional_and_omitted_when_unset() {
        let manifest = PluginManifest::new("Example", "1.0.0", PluginKind::Domain);
        let encoded = serde_json::to_value(&manifest).expect("manifest serializes");
        assert!(encoded.get("description").is_none());

        let described = PluginManifest::new("Example", "1.0.0", PluginKind::Domain)
            .with_description("Provides access to example domain data.");
        let encoded = serde_json::to_value(&described).expect("described manifest serializes");
        assert_eq!(encoded["description"], "Provides access to example domain data.");
        let decoded: PluginManifest = serde_json::from_value(encoded)
            .expect("described manifest deserializes");
        assert_eq!(decoded.description.as_deref(), Some("Provides access to example domain data."));
    }

    #[test]
    fn accepts_contract_v8_through_v12_but_rejects_versions_outside_supported_range() {
        for version in [8, 9, 10, 11, 12] {
            let mut manifest = manifest("SupportedPlugin");
            manifest.contract_version = version;
            assert!(
                validate_manifest(&manifest).is_ok(),
                "contract version {version} should be supported"
            );
        }

        for version in [7, 13] {
            let mut manifest = manifest("UnsupportedPlugin");
            manifest.contract_version = version;
            assert!(matches!(
                validate_manifest(&manifest),
                Err(PluginCatalogError::UnsupportedContractVersion { .. })
            ));
        }
    }

    #[test]
    fn endpoint_authorization_defaults_to_permission_checked_and_round_trips() {
        let endpoint = PluginEndpointDescriptor::get("list", "/items");
        assert_eq!(
            endpoint.authorization,
            PluginEndpointAuthorization::PermissionChecked
        );

        let authenticated = PluginEndpointDescriptor::get("list", "/items").authenticated_only();
        assert_eq!(
            authenticated.authorization,
            PluginEndpointAuthorization::AuthenticatedOnly
        );

        let encoded = serde_json::to_value(&authenticated).expect("endpoint serializes");
        assert_eq!(encoded["authorization"], "authenticated_only");
        let decoded: PluginEndpointDescriptor = serde_json::from_value(encoded)
            .expect("endpoint deserializes");
        assert_eq!(
            decoded.authorization,
            PluginEndpointAuthorization::AuthenticatedOnly
        );

        let process_scoped = PluginEndpointDescriptor::get("by-process", "/items")
            .process_scoped();
        let encoded = serde_json::to_value(&process_scoped).expect("endpoint serializes");
        assert_eq!(encoded["authorization"], "process_scoped");
        let decoded: PluginEndpointDescriptor = serde_json::from_value(encoded)
            .expect("process-scoped endpoint deserializes");
        assert_eq!(
            decoded.authorization,
            PluginEndpointAuthorization::ProcessScoped
        );

        let template_scoped = PluginEndpointDescriptor::get("by-template", "/templates")
            .template_scoped();
        let encoded = serde_json::to_value(&template_scoped).expect("endpoint serializes");
        assert_eq!(encoded["authorization"], "template_scoped");
        let decoded: PluginEndpointDescriptor = serde_json::from_value(encoded)
            .expect("template-scoped endpoint deserializes");
        assert_eq!(
            decoded.authorization,
            PluginEndpointAuthorization::TemplateScoped
        );
    }

    #[test]
    fn legacy_manifest_without_authorization_keeps_permission_checked_default() {
        let json = r#"{
            "contract_version": 9,
            "name": "LegacyPlugin",
            "version": "1.0.0",
            "kind": "Domain",
            "endpoints": [{
                "id": "list",
                "method": "Get",
                "path": "/items",
                "consumes": null,
                "produces": "application/json",
                "max_body_bytes": null,
                "request_body": null,
                "query_parameters": [],
                "tag": null,
                "summary": null,
                "description": null
            }]
        }"#;

        let parsed: PluginManifest = serde_json::from_str(json)
            .expect("legacy endpoint without authorization remains readable");
        assert_eq!(
            parsed.endpoints[0].authorization,
            PluginEndpointAuthorization::PermissionChecked
        );
        assert!(PluginCatalog::from_manifests([parsed]).is_ok());
    }

    #[test]
    fn rejects_authenticated_only_policy_on_contract_v9_manifest() {
        let mut legacy = manifest("LegacyPlugin");
        legacy.contract_version = 9;
        legacy.endpoints.push(
            PluginEndpointDescriptor::get("list", "/items").authenticated_only()
        );

        assert!(matches!(
            validate_manifest(&legacy),
            Err(PluginCatalogError::UnsupportedEndpointAuthorization { .. })
        ));
    }

    #[test]
    fn rejects_scoped_authorization_policies_on_contract_v10_manifests() {
        for endpoint in [
            PluginEndpointDescriptor::get("by-process", "/items").process_scoped(),
            PluginEndpointDescriptor::get("by-template", "/templates").template_scoped(),
        ] {
            let mut manifest = manifest("ScopedAuthorizationPlugin");
            manifest.contract_version = 10;
            manifest.endpoints.push(endpoint);

            assert!(matches!(
                validate_manifest(&manifest),
                Err(PluginCatalogError::UnsupportedEndpointAuthorization {
                    required_contract_version: PLUGIN_ENDPOINT_SCOPED_AUTHORIZATION_CONTRACT_VERSION,
                    ..
                })
            ));
        }
    }

    #[test]
    fn accepts_scoped_authorization_policies_on_contract_v11_manifests() {
        let mut manifest = manifest("ScopedAuthorizationPlugin");
        manifest.endpoints.push(
            PluginEndpointDescriptor::get("by-process", "/items").process_scoped()
        );
        manifest.endpoints.push(
            PluginEndpointDescriptor::get("by-template", "/templates").template_scoped()
        );
        assert!(validate_manifest(&manifest).is_ok());
    }

    #[test]
    fn accepts_plugin_description_on_contract_v9_after_contract_v10_introduction() {
        let mut described = manifest("DescribedPlugin");
        described.contract_version = 9;
        described.description = Some("A legacy but valid description".to_owned());
        assert!(validate_manifest(&described).is_ok());
    }

    #[test]
    fn rejects_description_on_legacy_v8_manifest() {
        let mut legacy = manifest("LegacyPluginWithDescription");
        legacy.contract_version = 8;
        legacy.description = Some("Description requires contract v9".to_owned());

        assert!(matches!(
            validate_manifest(&legacy),
            Err(PluginCatalogError::InvalidPluginDescription { .. })
        ));
    }

    #[test]
    fn rejects_empty_multiline_and_oversized_plugin_descriptions() {
        let mut empty = manifest("EmptyDescription");
        empty.description = Some("   ".to_owned());
        assert!(matches!(
            validate_manifest(&empty),
            Err(PluginCatalogError::InvalidPluginDescription { .. })
        ));

        let mut multiline = manifest("MultilineDescription");
        multiline.description = Some("first line\nsecond line".to_owned());
        assert!(matches!(
            validate_manifest(&multiline),
            Err(PluginCatalogError::InvalidPluginDescription { .. })
        ));

        let mut oversized = manifest("OversizedDescription");
        oversized.description = Some("x".repeat(MAX_PLUGIN_DESCRIPTION_CHARS + 1));
        assert!(matches!(
            validate_manifest(&oversized),
            Err(PluginCatalogError::InvalidPluginDescription { .. })
        ));
    }

    #[test]
    fn rejects_removed_function_manifest_field() {
        let json =
            r#"{
            "contract_version": 9,
            "name": "LegacyPlugin",
            "version": "1.0.0",
            "kind": "Domain",
            "functions": [],
            "endpoints": []
        }"#;

        assert!(serde_json::from_str::<PluginManifest>(json).is_err());
    }

    #[test]
    fn rejects_duplicate_routes_after_path_normalization() {
        let mut first = manifest("First");
        first.endpoints.push(PluginEndpointDescriptor::get("one", "/example"));
        let mut second = manifest("Second");
        second.endpoints.push(PluginEndpointDescriptor::get("two", "/EXAMPLE/"));

        let error = PluginCatalog::from_manifests([first, second]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::DuplicateRoute { .. }));
    }

    #[test]
    fn rejects_plugin_override_of_static_master_data_route() {
        let mut plugin = manifest("BadPlugin");
        plugin.endpoints.push(PluginEndpointDescriptor::get("login", "/login"));

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::ReservedRoute { .. }));
    }

    #[test]
    fn rejects_plugin_override_of_static_plugin_catalog_route() {
        let mut plugin = manifest("BadPlugin");
        plugin.endpoints.push(PluginEndpointDescriptor::get("catalog", "/pluginCatalog"));

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::ReservedRoute { .. }));
    }

    #[test]
    fn rejects_unbounded_plugin_request_body() {
        let mut plugin = manifest("BadPlugin");
        let mut endpoint = PluginEndpointDescriptor::post("upload", "/upload");
        endpoint.consumes = Some("application/json".to_owned());
        plugin.endpoints.push(endpoint);

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::InvalidEndpointBodyContract { .. }));
    }

    #[test]
    fn rejects_response_header_injection_via_media_type() {
        let mut plugin = manifest("BadPlugin");
        let mut endpoint = PluginEndpointDescriptor::get("download", "/download");
        endpoint.produces = "application/json\r\nX-Test: injected".to_owned();
        plugin.endpoints.push(endpoint);

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::InvalidEndpointMediaType { .. }));
    }

    #[test]
    fn rejects_duplicate_query_parameter_names_case_insensitively() {
        let mut plugin = manifest("BadPlugin");
        let endpoint = PluginEndpointDescriptor::get("search", "/search")
            .query_parameter(PluginQueryParameterDescriptor::required("query"))
            .query_parameter(PluginQueryParameterDescriptor::optional("QUERY"));
        plugin.endpoints.push(endpoint);

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::DuplicateEndpointQueryParameter { .. }));
    }

    #[test]
    fn preserves_valid_query_parameter_contract() {
        let mut plugin = manifest("SearchPlugin");
        plugin.endpoints.push(
            PluginEndpointDescriptor::get("search", "/search").query_parameter(
                PluginQueryParameterDescriptor::required("query")
                    .documented("Serialized search expression")
                    .example("table=records")
                    .multiline()
            )
        );

        let catalog = PluginCatalog::from_manifests([plugin]).unwrap();
        let parameter = &catalog.endpoints[0].endpoint.query_parameters[0];

        assert_eq!(parameter.name, "query");
        assert!(parameter.required);
        assert!(parameter.multiline);
        assert_eq!(parameter.example.as_deref(), Some("table=records"));
    }

    #[test]
    fn preserves_valid_request_body_documentation() {
        let mut plugin = manifest("UploadPlugin");
        plugin.endpoints.push(
            PluginEndpointDescriptor::post("upload", "/upload")
                .json_body(JSON_BODY_LIMIT)
                .request_body_description("Structured upload request")
                .request_body_example(
                    serde_json::json!({
                    "items": [
                        {
                            "id": "example-id",
                            "enabled": true
                        }
                    ]
                })
                )
        );

        let catalog = PluginCatalog::from_manifests([plugin]).unwrap();
        let body = catalog.endpoints[0].endpoint.request_body.as_ref().unwrap();

        assert_eq!(body.description.as_deref(), Some("Structured upload request"));
        assert_eq!(body.example.as_ref().unwrap()["items"][0]["id"], "example-id");
    }

    #[test]
    fn rejects_request_body_example_without_body_contract() {
        let mut plugin = manifest("BadPlugin");
        plugin.endpoints.push(
            PluginEndpointDescriptor::post("upload", "/upload").request_body_example(
                serde_json::json!({ "value": true })
            )
        );

        let error = PluginCatalog::from_manifests([plugin]).unwrap_err();
        assert!(matches!(error, PluginCatalogError::InvalidEndpointBodyContract { .. }));
    }

    #[test]
    fn resolves_endpoint_owner_from_http_contract_without_name_derivation() {
        let mut first = manifest("ExampleDomainPlugin");
        first.endpoints.push(
            PluginEndpointDescriptor::get("alpha-operation", "/alpha-resource")
        );

        let mut second = manifest("AnotherExamplePlugin");
        second.endpoints.push(PluginEndpointDescriptor::get("beta-operation", "/beta-resource"));

        let catalog = PluginCatalog::from_manifests([first, second]).unwrap();

        assert_eq!(
            catalog.plugin_for_endpoint(PluginHttpMethod::Get, "/alpha-resource"),
            Some("ExampleDomainPlugin")
        );
        assert_eq!(
            catalog.plugin_for_endpoint(PluginHttpMethod::Get, "/beta-resource"),
            Some("AnotherExamplePlugin")
        );
        assert_eq!(catalog.plugin_for_endpoint(PluginHttpMethod::Post, "/alpha-resource"), None);
    }

    #[test]
    fn accepts_declared_routes_for_an_example_domain_plugin() {
        let mut plugin = manifest("ExampleDomainPlugin");
        plugin.endpoints.extend([
            PluginEndpointDescriptor::get("list-items", "/items"),
            PluginEndpointDescriptor::get("count-items", "/item-count"),
            PluginEndpointDescriptor::post("create-item", "/items"),
        ]);

        let catalog = PluginCatalog::from_manifests([plugin]).unwrap();

        assert_eq!(
            catalog.plugin_for_endpoint(PluginHttpMethod::Get, "/item-count"),
            Some("ExampleDomainPlugin")
        );
        assert_eq!(
            catalog.plugin_for_endpoint(PluginHttpMethod::Get, "/items"),
            Some("ExampleDomainPlugin")
        );
        assert_eq!(
            catalog.plugin_for_endpoint(PluginHttpMethod::Post, "/items"),
            Some("ExampleDomainPlugin")
        );
    }
}


#[cfg(test)]
mod request_correlation_tests {
    use super::*;

    #[test]
    fn synchronous_request_correlation_scope_is_restored_after_nested_calls() {
        let outer = Uuid::new_v4();
        let inner = Uuid::new_v4();

        with_request_correlation_id(Some(outer), || {
            assert_eq!(current_request_correlation_id(), Some(outer));
            with_request_correlation_id(Some(inner), || {
                assert_eq!(current_request_correlation_id(), Some(inner));
            });
            assert_eq!(current_request_correlation_id(), Some(outer));
        });

        assert_eq!(current_request_correlation_id(), None);
    }

    #[test]
    fn async_request_correlation_scope_is_visible_to_runtime_loggers() {
        let request_id = Uuid::new_v4();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test Tokio runtime");

        runtime.block_on(with_request_correlation_id_async(Some(request_id), async move {
            assert_eq!(current_request_correlation_id(), Some(request_id));
            tokio::task::yield_now().await;
            assert_eq!(current_request_correlation_id(), Some(request_id));
        }));
    }

    #[test]
    fn endpoint_request_and_database_capability_keep_the_same_correlation_id() {
        let request_id = Uuid::new_v4();
        let endpoint_request = PluginEndpointRequest {
            request_id: Some(request_id),
            endpoint_id: "test".to_owned(),
            method: PluginHttpMethod::Get,
            raw_path: "/test".to_owned(),
            base_path: String::new(),
            raw_query: None,
            content_type: None,
            body: Vec::new(),
            principal: PluginPrincipal {
                user_id: "user".to_owned(),
                username: "user".to_owned(),
                given_name: String::new(),
                family_name: String::new(),
                groups: Vec::new(),
                session_id: "session".to_owned(),
            },
        };
        let encoded = serde_json::to_vec(&endpoint_request).unwrap();
        let decoded: PluginEndpointRequest = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.request_id, Some(request_id));

        let database_request = PluginDatabaseCapabilityRequest {
            request_id: Some(request_id),
            request: DatabaseRequest::Query(DatabaseContracts::QueryRequest {
                statement: "SELECT 1".to_owned(),
                parameters: Vec::new(),
                columns: Vec::new(),
            }),
        };
        let encoded = serde_json::to_vec(&database_request).unwrap();
        let decoded: PluginDatabaseCapabilityRequest = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.request_id, Some(request_id));
        assert_eq!(decoded.request, database_request.request);

        let wire_value: Value = serde_json::from_slice(&encoded).unwrap();
        assert!(wire_value.get("operation").is_some());
        assert!(wire_value.get("request").is_none());
        let request_id_text = request_id.to_string();
        assert_eq!(wire_value.get("request_id").and_then(Value::as_str), Some(request_id_text.as_str()));

        // The extra top-level field is ignored by legacy DataSource plugins that still decode the
        // original DatabaseRequest contract directly.
        let legacy: DatabaseRequest = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(legacy, decoded.request);

        let raw_database_request = serde_json::to_vec(&database_request.request).unwrap();
        let legacy_adapter: PluginDatabaseCapabilityRequest =
            serde_json::from_slice(&raw_database_request).unwrap();
        assert_eq!(legacy_adapter.request_id, None);
        assert_eq!(legacy_adapter.request, database_request.request);
    }
}

#[cfg(test)]
mod plugin_host_abi_tests {
    use super::*;

    unsafe extern "C" fn dummy_log(_level: u8, _message: PluginAbi::AbiSlice) {}

    #[test]
    fn abi_host_services_are_reconstructed_without_rust_owned_ffi_types() {
        let directory = b"/plugins/example-datasource".to_vec();
        let host = PluginHostServicesV2::new(
            dummy_log,
            None,
            None,
            PluginAbi::AbiSlice::from_bytes(&directory)
        );

        let services = PluginHostServices::from_abi(host).expect("host services must decode");
        assert_eq!(services.version, PLUGIN_ABI_VERSION_V2);
        assert_eq!(services.plugin_directory(), Some(PathBuf::from("/plugins/example-datasource")));
        assert_eq!(
            services.plugin_configuration_directory("plugin_name"),
            Some(PathBuf::from("/plugins/example-datasource/_configuration/plugin_name"))
        );
        assert!(services.plugin_configuration_directory("../outside").is_none());
        assert!(services.plugin_configuration_directory("nested/name").is_none());
        assert!(services.plugin_configuration_directory("").is_none());
        assert!(services.database.is_none());
    }
}

#[cfg(test)]
mod endpoint_response_tests {
    use super::PluginEndpointResponse;

    #[test]
    fn no_content_response_is_204_with_an_empty_body() {
        let response = PluginEndpointResponse::no_content();
        assert_eq!(response.status, 204);
        assert!(response.content_type.is_empty());
        assert!(response.body.is_empty());
        assert!(response.headers.is_empty());
    }
}

#[cfg(test)]
mod endpoint_error_display_handling_tests {
    use super::{
        PluginEndpointDisplayHandling,
        PluginEndpointDisplaySeverity,
        PluginEndpointDisplayBehavior,
        PluginEndpointError,
    };

    #[test]
    fn legacy_error_payload_without_display_handling_remains_readable() {
        let encoded = r#"{
            "status": 409,
            "code": "process_already_completed",
            "user_message": "The process is already completed.",
            "detailed_message": null
        }"#;

        let error: PluginEndpointError = serde_json::from_str(encoded)
            .expect("legacy endpoint error without display handling deserializes");

        assert_eq!(error.display_handling, None);
        let reencoded = serde_json::to_value(error).expect("legacy endpoint error serializes");
        assert!(reencoded.get("display_handling").is_none());
    }

    #[test]
    fn display_handling_uses_stable_snake_case_wire_values() {
        let error = PluginEndpointError::bad_request(
            "process_already_completed",
            "The process is already completed.",
            "The process has already reached its final state."
        ).with_display_handling(PluginEndpointDisplayHandling {
            severity: PluginEndpointDisplaySeverity::Warning,
            behavior: PluginEndpointDisplayBehavior::Transient,
        });

        let encoded = serde_json::to_value(&error).expect("endpoint error serializes");
        assert_eq!(
            encoded["display_handling"],
            serde_json::json!({
                "severity": "warning",
                "behavior": "transient"
            })
        );

        let decoded: PluginEndpointError = serde_json::from_value(encoded)
            .expect("endpoint error with display handling deserializes");
        assert_eq!(decoded, error);

        let persistent_error = PluginEndpointError::internal(
            "database_operation_failed",
            "The operation failed.",
            "Database connection failed."
        ).with_display_handling(PluginEndpointDisplayHandling {
            severity: PluginEndpointDisplaySeverity::Error,
            behavior: PluginEndpointDisplayBehavior::Dismissable,
        });
        let persistent_wire = serde_json::to_value(&persistent_error)
            .expect("manual error presentation serializes");
        assert_eq!(persistent_wire["display_handling"]["severity"], "error");
        assert_eq!(persistent_wire["display_handling"]["behavior"], "dismissable");
    }

    #[test]
    fn constructors_leave_display_handling_unset_until_requested() {
        let error = PluginEndpointError::internal(
            "database_operation_failed",
            "The operation failed.",
            "Database connection failed."
        );

        assert_eq!(error.display_handling, None);
    }
}
