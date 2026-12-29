use crate::upnp::soap::write_escaped;
use crate::upnp::{
    DEVICE_TYPE, PATH_CTL_CONN_MGR, PATH_CTL_CONTENT_DIR, PATH_EVT_CONN_MGR, PATH_EVT_CONTENT_DIR,
    PATH_SCPD_CONN_MGR, PATH_SCPD_CONTENT_DIR, SERVICE_CONNECTION_MANAGER,
    SERVICE_CONNECTION_MANAGER_ID, SERVICE_CONTENT_DIRECTORY, SERVICE_CONTENT_DIRECTORY_ID,
};

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub friendly_name: String,
    pub udn: String,
    pub manufacturer: String,
    pub model_name: String,
    pub model_number: String,
}

pub fn device_description(info: &DeviceInfo) -> Vec<u8> {
    let mut name = String::new();
    let mut udn = String::new();
    let mut mfg = String::new();
    let mut model = String::new();
    let mut model_no = String::new();
    write_escaped(&mut name, &info.friendly_name);
    write_escaped(&mut udn, &info.udn);
    write_escaped(&mut mfg, &info.manufacturer);
    write_escaped(&mut model, &info.model_name);
    write_escaped(&mut model_no, &info.model_number);

    // URLBase intentionally omitted so clients resolve relative URLs against the request Host.
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">\n  \
<specVersion><major>1</major><minor>0</minor></specVersion>\n  \
<device>\n    \
<deviceType>{DEVICE_TYPE}</deviceType>\n    \
<friendlyName>{name}</friendlyName>\n    \
<manufacturer>{mfg}</manufacturer>\n    \
<modelName>{model}</modelName>\n    \
<modelNumber>{model_no}</modelNumber>\n    \
<UDN>{udn}</UDN>\n    \
<dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>\n    \
<serviceList>\n      \
<service>\n        \
<serviceType>{SERVICE_CONTENT_DIRECTORY}</serviceType>\n        \
<serviceId>{SERVICE_CONTENT_DIRECTORY_ID}</serviceId>\n        \
<SCPDURL>{PATH_SCPD_CONTENT_DIR}</SCPDURL>\n        \
<controlURL>{PATH_CTL_CONTENT_DIR}</controlURL>\n        \
<eventSubURL>{PATH_EVT_CONTENT_DIR}</eventSubURL>\n      \
</service>\n      \
<service>\n        \
<serviceType>{SERVICE_CONNECTION_MANAGER}</serviceType>\n        \
<serviceId>{SERVICE_CONNECTION_MANAGER_ID}</serviceId>\n        \
<SCPDURL>{PATH_SCPD_CONN_MGR}</SCPDURL>\n        \
<controlURL>{PATH_CTL_CONN_MGR}</controlURL>\n        \
<eventSubURL>{PATH_EVT_CONN_MGR}</eventSubURL>\n      \
</service>\n    \
</serviceList>\n    \
<presentationURL>/</presentationURL>\n  \
</device>\n\
</root>\n"
    )
    .into_bytes()
}
