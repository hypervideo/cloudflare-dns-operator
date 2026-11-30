use crate::{
    dns::cloudflare::CloudflareApi,
    dns_check::DnsCheckSender,
    resources::CloudflareDNSRecord,
};
use std::collections::HashMap;
use tokio::sync::Mutex;

/// Returns the cache key for [`Context::dns_lookup_success`].
/// Uses the object UID so a recreated record with the same namespace and name starts fresh,
/// falling back to `{ns}:{name}` when no UID is set.
pub fn dns_lookup_key(resource: &CloudflareDNSRecord) -> String {
    if let Some(uid) = resource.metadata.uid.as_deref().filter(|uid| !uid.is_empty()) {
        return uid.to_string();
    }
    let ns = resource.metadata.namespace.as_deref().unwrap_or("default");
    let name = resource.metadata.name.as_deref().unwrap_or_default();
    format!("{ns}:{name}")
}

/// Holds state shared by the controller and other processes such as the DNS watcher.
pub struct Context {
    pub client: kube::Client,
    pub cloudflare_api: CloudflareApi,
    pub do_dns_check: bool,
    pub dns_check_tx: DnsCheckSender,
    /// Maps CloudflareDNSRecord identity (UID, or `{ns}:{name}` if unset) to DNS lookup results.
    pub dns_lookup_success: Mutex<HashMap<String, bool>>,
    /// Serializes `apply` and `cleanup` in this process so reference counts and status writes do not race.
    // lessismore: one global lock + a full cluster list per apply is simple and fine at current scale (~300 records);
    // revisit with per-name locking if reconcile queue wait times grow or record counts reach the thousands.
    pub reconcile_lock: Mutex<()>,
}
