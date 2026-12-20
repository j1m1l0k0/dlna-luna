//! Error types shared across the application.

use std::path::PathBuf;

/// Convenient result alias used by most fallible application APIs.
pub type AppResult<T> = Result<T, AppError>;

/// Top-level application error.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("invalid network address: {0}")]
    Address(String),

    #[error("HTTP server error: {0}")]
    Http(String),

    #[error("UPnP protocol error: {0}")]
    Upnp(String),

    #[error("device error: {0}")]
    Device(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("{0}")]
    Other(String),
}

impl AppError {
    /// Attach a filesystem path to an I/O error.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value.to_string())
    }
}

impl From<std::io::Error> for AppError {
    fn from(value: std::io::Error) -> Self {
        Self::Other(value.to_string())
    }
}

/// SOAP/UPnP error codes used by the control point and server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpnpErrorCode {
    InvalidAction = 401,
    InvalidArgs = 402,
    ActionFailed = 501,
    ArgumentValueInvalid = 600,
    ArgumentValueOutOfRange = 601,
    OptionalActionNotImplemented = 602,
    OutOfMemory = 603,
    HumanInterventionRequired = 604,
    StringArgumentTooLong = 605,
    ActionNotAuthorized = 606,
    InvalidConnectionReference = 706,
    UnsupportedSearchCriteria = 708,
    UnsupportedSortCriteria = 709,
    NoSuchObject = 701,
    InvalidCurrentTagValue = 702,
    RestrictedObject = 710,
    NoSuchContainer = 720,
    CannotProcessRequest = 735,
    UnsupportedResource = 714,
    ResourceNotFound = 718,
    CannotExportResource = 719,
}

impl UpnpErrorCode {
    pub fn description(self) -> &'static str {
        match self {
            Self::InvalidAction => "Invalid Action",
            Self::InvalidArgs => "Invalid Args",
            Self::ActionFailed => "Action Failed",
            Self::ArgumentValueInvalid => "Argument Value Invalid",
            Self::ArgumentValueOutOfRange => "Argument Value Out of Range",
            Self::OptionalActionNotImplemented => "Optional Action Not Implemented",
            Self::OutOfMemory => "Out of Memory",
            Self::HumanInterventionRequired => "Human Intervention Required",
            Self::StringArgumentTooLong => "String Argument Too Long",
            Self::ActionNotAuthorized => "Action not authorized",
            Self::InvalidConnectionReference => "Invalid connection reference",
            Self::UnsupportedSearchCriteria => "Unsupported or invalid search criteria",
            Self::UnsupportedSortCriteria => "Unsupported or invalid sort criteria",
            Self::NoSuchObject => "No such object",
            Self::InvalidCurrentTagValue => "Invalid current tag value",
            Self::RestrictedObject => "Restricted object",
            Self::NoSuchContainer => "No such container",
            Self::CannotProcessRequest => "Cannot process the request",
            Self::UnsupportedResource => "Unsupported or invalid resource",
            Self::ResourceNotFound => "Resource not found",
            Self::CannotExportResource => "Cannot export resource",
        }
    }
}

/// A UPnP SOAP fault, carried as an error code + description.
#[derive(Debug, Clone)]
pub struct UpnpFault {
    pub code: UpnpErrorCode,
    pub description: String,
}

impl UpnpFault {
    pub fn new(code: UpnpErrorCode) -> Self {
        Self {
            code,
            description: code.description().to_string(),
        }
    }

    pub fn with_description(code: UpnpErrorCode, description: impl Into<String>) -> Self {
        Self {
            code,
            description: description.into(),
        }
    }
}

impl std::fmt::Display for UpnpFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UPnP error {}: {}", self.code as u16, self.description)
    }
}

impl std::error::Error for UpnpFault {}

impl From<UpnpFault> for AppError {
    fn from(value: UpnpFault) -> Self {
        Self::Upnp(value.to_string())
    }
}
