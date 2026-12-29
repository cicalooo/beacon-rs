pub mod connectionmanager;
pub mod contentdirectory;
pub mod device;
pub mod didl;
pub mod service;
pub mod soap;

pub const DEVICE_TYPE: &str = "urn:schemas-upnp-org:device:MediaServer:1";
pub const SERVICE_CONTENT_DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const SERVICE_CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
pub const SERVICE_CONTENT_DIRECTORY_ID: &str = "urn:upnp-org:serviceId:ContentDirectory";
pub const SERVICE_CONNECTION_MANAGER_ID: &str = "urn:upnp-org:serviceId:ConnectionManager";

pub const PATH_DEVICE_DESC: &str = "/rootDesc.xml";
pub const PATH_SCPD_CONTENT_DIR: &str = "/scpd/ContentDirectory.xml";
pub const PATH_CTL_CONTENT_DIR: &str = "/ctl/ContentDirectory";
pub const PATH_EVT_CONTENT_DIR: &str = "/evt/ContentDirectory";
pub const PATH_SCPD_CONN_MGR: &str = "/scpd/ConnectionManager.xml";
pub const PATH_CTL_CONN_MGR: &str = "/ctl/ConnectionManager";
pub const PATH_EVT_CONN_MGR: &str = "/evt/ConnectionManager";

pub const SCPD_CONTENT_DIRECTORY: &[u8] = include_bytes!("xml/ContentDirectory.xml");
pub const SCPD_CONNECTION_MANAGER: &[u8] = include_bytes!("xml/ConnectionManager.xml");
