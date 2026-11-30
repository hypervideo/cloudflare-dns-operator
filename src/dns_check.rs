use crate::{
    context::{
        dns_lookup_key,
        Context,
    },
    dns::lookup as dns_lookup,
    resources::CloudflareDNSRecord,
};
use futures::Stream;
use kube::{
    api::ListParams,
    runtime::reflector::{
        Lookup,
        ObjectRef,
    },
    Api,
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;

pub type DnsCheckSender = mpsc::Sender<DnsCheckRequest>;
pub type DnsCheckReceiver = mpsc::Receiver<DnsCheckRequest>;

pub enum DnsCheckRequest {
    CheckSingleRecord { name: String, namespace: String },
}

/// Try to resolve DNS records of `CloudflareDNSRecord` resources and compare them with the specified content. Will emit
/// object refs that will trigger resource updates through [`kube::runtime::Controller::reconcile_on`].
pub fn start_dns_check(
    ctx: Arc<Context>,
    mut dns_check_receiver: DnsCheckReceiver,
    check_interval: Option<Duration>,
    nameserver: SocketAddr,
) -> impl Stream<Item = ObjectRef<CloudflareDNSRecord>> + Send + 'static {
    async_stream::stream! {
        let Some(check_interval) = check_interval else {
            return;
        };

        let mut timer = tokio::time::interval(check_interval);
        let client = ctx.client.clone();

        loop {
            let (resources, is_full_list) = tokio::select! {
                _ = timer.tick() => {
                    let api = Api::<CloudflareDNSRecord>::all(client.clone());
                    match api.list(&ListParams::default()).await {
                        Ok(resources) => (resources.into_iter().collect(), true),
                        Err(err) => {
                            error!("Failed to list CloudflareDNSRecord resources: {:?}", err);
                            continue;
                        }
                    }
                },

                Some(request) = dns_check_receiver.recv() => {
                    match request {
                        DnsCheckRequest::CheckSingleRecord { name, namespace } => {
                            trace!("Request to check single DNS record {}/{}", namespace, name);
                            match Api::<CloudflareDNSRecord>::namespaced(client.clone(), &namespace).get(&name).await {
                                Ok(resource) => (vec![resource], false),
                                Err(err) => {
                                    error!("Failed to get CloudflareDNSRecord {}/{}: {}", namespace, name, err);
                                    continue;
                                }
                            }
                        },
                    }
                }
            };

            if is_full_list {
                let live_keys: HashSet<String> = resources
                    .iter()
                    .filter(|resource| resource.metadata.deletion_timestamp.is_none())
                    .map(dns_lookup_key)
                    .collect();
                ctx.dns_lookup_success
                    .lock()
                    .await
                    .retain(|key, _| live_keys.contains(key));
            }

            debug!("Checking DNS {} CloudflareDNSRecord resources", resources.len());

            for resource in resources {
                if resource.metadata.deletion_timestamp.is_some() {
                    continue;
                }

                let Some(name) = resource.metadata.name.clone() else {
                    error!("Resource has no name: {:?}", resource);
                    continue;
                };
                let Some(ns) = resource.metadata.namespace.clone() else {
                    error!("Resource has no namespace: {:?}", resource);
                    continue;
                };

                let label = format!("{ns}:{name}");
                let key = dns_lookup_key(&resource);

                if resource.status.clone().is_none() {
                    // Status should be set on first reconcile
                    warn!("Resource {label:?} has not yet a status");
                    continue;
                };

                let qname = &resource.spec.name;

                let Some(content) = resource.spec.lookup_content(&ctx.client, &ns).await.ok().flatten() else {
                    error!("unable to resolve content for CloudflareDNSRecord {label:?}");
                    continue;
                };

                let ty = resource.spec.ty.unwrap_or_default();

                let dns_record_data = match dns_lookup::resolve(qname, ty, nameserver).await {
                    Ok(Some(it)) => it,
                    Ok(None) => {
                        error!("Unable to resolve unsupported DNS record type: {ty:?} for {label:?}");
                        continue;
                    }
                    Err(err) => {
                        error!("Failed to resolve DNS record: {err:?} for {label:?}");
                        Vec::new()
                    }
                };

                let matches = dns_record_data.contains(&content);

                trace!(?label, ?key, ?dns_record_data, ?content, "Matches DNS record?");
                let changed = {
                    let mut dns_lookup_success = ctx.dns_lookup_success.lock().await;
                    let matched_before = dns_lookup_success.get(&key).cloned().unwrap_or(false);
                    let changed = matched_before != matches;
                    trace!(?label, ?key, ?matches, matched_before, changed, "DNS record matches");
                    dns_lookup_success.insert(key, matches);
                    changed
                };

                if changed {
                    yield resource.to_object_ref(());
                }
            }
        }
    }
}
