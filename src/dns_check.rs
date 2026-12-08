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
    collections::{
        HashMap,
        HashSet,
    },
    fmt,
    net::{
        IpAddr,
        SocketAddr,
    },
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{
        Instant,
        MissedTickBehavior,
    },
};

pub const DEFAULT_PENDING_RETRY_INTERVAL: Duration = Duration::from_secs(5);
pub const DEFAULT_PENDING_RETRY_CAP: Duration = Duration::from_secs(120);

pub type DnsCheckSender = mpsc::Sender<DnsCheckRequest>;
pub type DnsCheckReceiver = mpsc::Receiver<DnsCheckRequest>;

pub enum DnsCheckRequest {
    CheckSingleRecord { name: String, namespace: String },
}

/// Target nameserver for active DNS checks: either a literal socket address (`1.1.1.1:53`)
/// or a hostname with port (`henrik.ns.cloudflare.com:53`, port defaults to 53).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nameserver {
    Addr(SocketAddr),
    Host { host: String, port: u16 },
}

impl Nameserver {
    /// Resolves this nameserver to a [`SocketAddr`].
    ///
    /// Prefers IPv4 addresses when resolving a hostname because cluster pods often lack IPv6 egress.
    pub async fn resolve(&self) -> std::io::Result<SocketAddr> {
        match self {
            Nameserver::Addr(addr) => Ok(*addr),
            Nameserver::Host { host, port } => {
                let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), *port)).await?.collect();
                addrs
                    .iter()
                    .copied()
                    .find(SocketAddr::is_ipv4)
                    .or_else(|| addrs.first().copied())
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("nameserver hostname {host:?} resolved to no addresses"),
                        )
                    })
            }
        }
    }
}

impl From<SocketAddr> for Nameserver {
    fn from(addr: SocketAddr) -> Self {
        Nameserver::Addr(addr)
    }
}

impl fmt::Display for Nameserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Nameserver::Addr(addr) => write!(f, "{addr}"),
            Nameserver::Host { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

impl FromStr for Nameserver {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("nameserver must not be empty".to_string());
        }
        if let Ok(addr) = s.parse::<SocketAddr>() {
            if addr.port() == 0 {
                return Err(format!("nameserver port must be non-zero: {raw:?}"));
            }
            return Ok(Nameserver::Addr(addr));
        }
        if let Ok(ip) = s.parse::<IpAddr>() {
            return Ok(Nameserver::Addr(SocketAddr::new(ip, 53)));
        }
        if let Some(bracketed) = s.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            let ip = bracketed
                .parse::<IpAddr>()
                .map_err(|_| format!("invalid bracketed nameserver IP: {raw:?}"))?;
            return Ok(Nameserver::Addr(SocketAddr::new(ip, 53)));
        }
        if s.contains(['[', ']']) || s.chars().any(char::is_whitespace) {
            return Err(format!("invalid nameserver: {raw:?}"));
        }

        let (host, port) = match s.rsplit_once(':') {
            Some((host, port_str)) => {
                if host.is_empty() || host.contains(':') {
                    return Err(format!("invalid nameserver host: {raw:?}"));
                }
                if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("invalid nameserver port: {raw:?}"));
                }
                let port = port_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid nameserver port: {raw:?}"))?;
                if port == 0 {
                    return Err(format!("nameserver port must be non-zero: {raw:?}"));
                }
                (host, port)
            }
            None => (s, 53),
        };

        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(format!("invalid nameserver IP address: {raw:?}"));
        }

        Ok(Nameserver::Host {
            host: host.to_string(),
            port,
        })
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum BatchKind {
    FullList,
    SingleRequest,
    PendingRetry,
}

fn drop_if_pending_expired(pending_retries: &mut HashMap<(String, String), Instant>, key: &(String, String)) -> bool {
    if pending_retries
        .get(key)
        .is_none_or(|deadline| *deadline <= Instant::now())
    {
        pending_retries.remove(key);
        true
    } else {
        false
    }
}

fn arm_pending_retry(
    pending_retries: &mut HashMap<(String, String), Instant>,
    pending_timer: &mut tokio::time::Interval,
    ns: String,
    name: String,
    retry_interval: Duration,
    retry_cap: Duration,
) {
    if retry_interval.is_zero() || retry_cap.is_zero() {
        return;
    }
    let was_empty = pending_retries.is_empty();
    pending_retries.insert((ns, name), Instant::now() + retry_cap);
    if was_empty {
        pending_timer.reset();
    }
}

/// Try to resolve DNS records of `CloudflareDNSRecord` resources and compare them with the specified content. Will emit
/// object refs that will trigger resource updates through [`kube::runtime::Controller::reconcile_on`].
///
/// Records requested via [`DnsCheckRequest::CheckSingleRecord`] that do not match on the first check are retried every
/// `pending_retry_interval` for up to `pending_retry_cap`, then fall back to the periodic `check_interval` sweep.
pub fn start_dns_check(
    ctx: Arc<Context>,
    mut dns_check_receiver: DnsCheckReceiver,
    check_interval: Option<Duration>,
    nameserver: Nameserver,
    pending_retry_interval: Duration,
    pending_retry_cap: Duration,
) -> impl Stream<Item = ObjectRef<CloudflareDNSRecord>> + Send + 'static {
    async_stream::stream! {
        let Some(check_interval) = check_interval else {
            return;
        };

        let mut timer = tokio::time::interval(check_interval);
        let effective_retry_interval = if pending_retry_interval.is_zero() {
            Duration::from_secs(3600)
        } else {
            pending_retry_interval
        };
        let mut pending_timer = tokio::time::interval(effective_retry_interval);
        pending_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut pending_retries: HashMap<(String, String), Instant> = HashMap::new();
        let client = ctx.client.clone();

        loop {
            let (resources, batch_kind) = tokio::select! {
                _ = timer.tick() => {
                    let api = Api::<CloudflareDNSRecord>::all(client.clone());
                    match api.list(&ListParams::default()).await {
                        Ok(resources) => (resources.into_iter().collect(), BatchKind::FullList),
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
                            match Api::<CloudflareDNSRecord>::namespaced(client.clone(), &namespace).get_opt(&name).await {
                                Ok(Some(resource)) => {
                                    if resource.metadata.deletion_timestamp.is_some() {
                                        pending_retries.remove(&(namespace, name));
                                        continue;
                                    }
                                    arm_pending_retry(
                                        &mut pending_retries,
                                        &mut pending_timer,
                                        namespace,
                                        name,
                                        pending_retry_interval,
                                        pending_retry_cap,
                                    );
                                    (vec![resource], BatchKind::SingleRequest)
                                }
                                Ok(None) => {
                                    pending_retries.remove(&(namespace, name));
                                    continue;
                                }
                                Err(err) => {
                                    error!("Failed to get CloudflareDNSRecord {}/{}: {}", namespace, name, err);
                                    arm_pending_retry(
                                        &mut pending_retries,
                                        &mut pending_timer,
                                        namespace,
                                        name,
                                        pending_retry_interval,
                                        pending_retry_cap,
                                    );
                                    continue;
                                }
                            }
                        },
                    }
                },

                _ = pending_timer.tick(), if !pending_retries.is_empty() => {
                    let now = Instant::now();
                    pending_retries.retain(|_, deadline| *deadline > now);
                    if pending_retries.is_empty() {
                        continue;
                    }

                    let mut keys: Vec<(String, String)> = pending_retries.keys().cloned().collect();
                    keys.sort();
                    let mut batch = Vec::with_capacity(keys.len());
                    for key in keys {
                        if drop_if_pending_expired(&mut pending_retries, &key) {
                            continue;
                        }
                        let (namespace, name) = key;
                        match Api::<CloudflareDNSRecord>::namespaced(client.clone(), &namespace).get_opt(&name).await {
                            Ok(Some(resource)) => batch.push(resource),
                            Ok(None) => {
                                pending_retries.remove(&(namespace, name));
                            }
                            Err(err) => {
                                error!("Failed to get pending CloudflareDNSRecord {}/{}: {}", namespace, name, err);
                            }
                        }
                    }
                    if batch.is_empty() {
                        continue;
                    }
                    (batch, BatchKind::PendingRetry)
                }
            };

            if batch_kind == BatchKind::FullList {
                let live_keys: HashSet<String> = resources
                    .iter()
                    .filter(|resource| resource.metadata.deletion_timestamp.is_none())
                    .map(dns_lookup_key)
                    .collect();
                ctx.dns_lookup_success
                    .lock()
                    .await
                    .retain(|key, _| live_keys.contains(key));

                let now = Instant::now();
                let live_names: HashSet<(&str, &str)> = resources
                    .iter()
                    .filter(|resource| resource.metadata.deletion_timestamp.is_none())
                    .filter_map(|resource| {
                        Some((
                            resource.metadata.namespace.as_deref()?,
                            resource.metadata.name.as_deref()?,
                        ))
                    })
                    .collect();
                pending_retries.retain(|(ns, name), deadline| {
                    *deadline > now && live_names.contains(&(ns.as_str(), name.as_str()))
                });
            }

            if resources.is_empty() {
                continue;
            }

            let nameserver_addr = match nameserver.resolve().await {
                Ok(addr) => addr,
                Err(err) => {
                    error!(%nameserver, "Failed to resolve DNS check nameserver: {err}");
                    continue;
                }
            };

            debug!(
                "Checking DNS {} CloudflareDNSRecord resources via {}",
                resources.len(),
                nameserver_addr
            );

            for resource in resources {
                let Some(name) = resource.metadata.name.clone() else {
                    error!("Resource has no name: {:?}", resource);
                    continue;
                };
                let Some(ns) = resource.metadata.namespace.clone() else {
                    error!("Resource has no namespace: {:?}", resource);
                    continue;
                };
                let pending_key = (ns.clone(), name.clone());

                if resource.metadata.deletion_timestamp.is_some() {
                    pending_retries.remove(&pending_key);
                    continue;
                }

                if batch_kind == BatchKind::PendingRetry
                    && drop_if_pending_expired(&mut pending_retries, &pending_key)
                {
                    continue;
                }

                let label = format!("{ns}:{name}");
                let key = dns_lookup_key(&resource);

                if resource.status.is_none() {
                    // Status should be set on first reconcile
                    warn!("Resource {label:?} has not yet a status");
                    continue;
                }

                let qname = &resource.spec.name;

                let Some(content) = resource.spec.lookup_content(&ctx.client, &ns).await.ok().flatten() else {
                    error!("unable to resolve content for CloudflareDNSRecord {label:?}");
                    continue;
                };

                if batch_kind == BatchKind::PendingRetry
                    && drop_if_pending_expired(&mut pending_retries, &pending_key)
                {
                    continue;
                }

                let ty = resource.spec.ty.unwrap_or_default();

                let dns_record_data = match dns_lookup::resolve(qname, ty, nameserver_addr).await {
                    Ok(Some(it)) => it,
                    Ok(None) => {
                        error!("Unable to resolve unsupported DNS record type: {ty:?} for {label:?}");
                        pending_retries.remove(&pending_key);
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

                if matches {
                    pending_retries.remove(&pending_key);
                }

                if changed {
                    yield resource.to_object_ref(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dns::cloudflare::CloudflareApi,
        resources::CloudflareDNSRecordStatus,
    };
    use futures::StreamExt as _;
    use http::{
        Method,
        Request,
        Response,
    };
    use kube::client::Body;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;

    #[tokio::test]
    async fn nameserver_parses_ip_and_hostname_and_resolves_localhost() {
        assert_eq!(
            "1.1.1.1:53".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("1.1.1.1:53".parse().unwrap())
        );
        assert_eq!(
            "1.1.1.1".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("1.1.1.1:53".parse().unwrap())
        );
        assert_eq!(
            " 1.1.1.1 ".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("1.1.1.1:53".parse().unwrap())
        );
        assert_eq!(
            "::1".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("[::1]:53".parse().unwrap())
        );
        assert_eq!(
            "[::1]".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("[::1]:53".parse().unwrap())
        );
        assert_eq!(
            "[::1]:5353".parse::<Nameserver>().unwrap(),
            Nameserver::Addr("[::1]:5353".parse().unwrap())
        );
        assert_eq!(
            "henrik.ns.cloudflare.com:53".parse::<Nameserver>().unwrap(),
            Nameserver::Host {
                host: "henrik.ns.cloudflare.com".to_string(),
                port: 53,
            }
        );
        assert_eq!(
            "henrik.ns.cloudflare.com".parse::<Nameserver>().unwrap(),
            Nameserver::Host {
                host: "henrik.ns.cloudflare.com".to_string(),
                port: 53,
            }
        );

        assert!("".parse::<Nameserver>().is_err());
        assert!(":53".parse::<Nameserver>().is_err());
        assert!("henrik.ns.cloudflare.com:0".parse::<Nameserver>().is_err());
        assert!("1.1.1.1:0".parse::<Nameserver>().is_err());
        assert!("[::1]:0".parse::<Nameserver>().is_err());
        assert!("henrik.ns.cloudflare.com:abc".parse::<Nameserver>().is_err());
        assert!("henrik.ns.cloudflare.com:+53".parse::<Nameserver>().is_err());
        assert!("1.1.1".parse::<Nameserver>().is_err());
        assert!("bad host:53".parse::<Nameserver>().is_err());

        let ns = "localhost:5353".parse::<Nameserver>().unwrap();
        let resolved = ns.resolve().await.expect("localhost should resolve");
        assert!(resolved.is_ipv4(), "expected IPv4 preference, got {resolved}");
        assert_eq!(resolved.port(), 5353);
    }

    fn encode_dns_name(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for label in name.trim_end_matches('.').split('.') {
            assert!(!label.is_empty() && label.len() <= 63);
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        out
    }

    #[derive(Clone)]
    enum MockAnswer {
        A([u8; 4]),
        Aaaa([u8; 16]),
        Cname(String),
        Mx(u16, String),
        Txt(String),
        Ns(String),
    }

    impl MockAnswer {
        fn qtype(&self) -> u16 {
            match self {
                Self::A(_) => 1,
                Self::Ns(_) => 2,
                Self::Cname(_) => 5,
                Self::Mx(_, _) => 15,
                Self::Txt(_) => 16,
                Self::Aaaa(_) => 28,
            }
        }

        fn rdata(&self) -> Vec<u8> {
            match self {
                Self::A(ip) => ip.to_vec(),
                Self::Aaaa(ip) => ip.to_vec(),
                Self::Cname(target) | Self::Ns(target) => encode_dns_name(target),
                Self::Mx(pref, exchange) => {
                    let mut out = pref.to_be_bytes().to_vec();
                    out.extend_from_slice(&encode_dns_name(exchange));
                    out
                }
                Self::Txt(text) => {
                    assert!(text.len() <= 255);
                    let mut out = Vec::with_capacity(1 + text.len());
                    out.push(text.len() as u8);
                    out.extend_from_slice(text.as_bytes());
                    out
                }
            }
        }
    }

    async fn spawn_mock_dns_server<F>(respond: F) -> (SocketAddr, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, u16) -> Option<MockAnswer> + Send + 'static,
    {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
                if len < 12 {
                    continue;
                }
                let mut q_end = 12;
                let mut labels = Vec::new();
                while q_end < len && buf[q_end] != 0 {
                    let label_len = buf[q_end] as usize;
                    if q_end + 1 + label_len > len {
                        break;
                    }
                    labels.push(String::from_utf8_lossy(&buf[q_end + 1..q_end + 1 + label_len]).to_ascii_lowercase());
                    q_end += 1 + label_len;
                }
                if q_end + 5 > len {
                    continue;
                }
                let qtype = u16::from_be_bytes([buf[q_end + 1], buf[q_end + 2]]);
                q_end += 5;
                let qname = labels.join(".");

                let mut resp = Vec::with_capacity(q_end + 64);
                resp.extend_from_slice(&buf[0..2]);
                if let Some(ans) = respond(&qname, qtype) {
                    let rdata = ans.rdata();
                    // QR=1, AA=1, RD=1, RA=1, RCODE=0 (NOERROR)
                    resp.extend_from_slice(&[0x85, 0x80]);
                    resp.extend_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
                    resp.extend_from_slice(&buf[12..q_end]);
                    resp.extend_from_slice(&[0xc0, 0x0c]);
                    resp.extend_from_slice(&ans.qtype().to_be_bytes());
                    resp.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x3c]);
                    resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
                    resp.extend_from_slice(&rdata);
                } else {
                    // QR=1, AA=1, RD=1, RA=1, RCODE=3 (NXDOMAIN)
                    resp.extend_from_slice(&[0x85, 0x83]);
                    resp.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
                    resp.extend_from_slice(&buf[12..q_end]);
                }
                let _ = socket.send_to(&resp, peer).await;
            }
        });
        (addr, handle)
    }

    async fn spawn_toggleable_dns_server(
        answers: Arc<StdMutex<HashMap<String, [u8; 4]>>>,
        query_counts: Arc<StdMutex<HashMap<String, usize>>>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        spawn_mock_dns_server(move |qname, _qtype| {
            *query_counts.lock().unwrap().entry(qname.to_string()).or_insert(0) += 1;
            answers.lock().unwrap().get(qname).copied().map(MockAnswer::A)
        })
        .await
    }

    fn make_record(name: &str, uid: &str, dns_name: &str, ip: &str) -> CloudflareDNSRecord {
        let spec = json!({
            "name": dns_name,
            "content": { "value": ip },
            "zone": { "id": { "value": "zone-1" } }
        });
        let mut record = CloudflareDNSRecord::new(name, serde_json::from_value(spec).unwrap());
        record.metadata.namespace = Some("app".to_string());
        record.metadata.uid = Some(uid.to_string());
        record.status = Some(CloudflareDNSRecordStatus {
            record_id: format!("rec-{name}"),
            zone_id: "zone-1".to_string(),
            pending: true,
            conditions: None,
        });
        record
    }

    #[tokio::test]
    async fn pending_record_retries_until_dns_matches_and_stops_after_cap() {
        let answers = Arc::new(StdMutex::new(HashMap::<String, [u8; 4]>::new()));
        let query_counts = Arc::new(StdMutex::new(HashMap::<String, usize>::new()));
        let (dns_addr, dns_server) = spawn_toggleable_dns_server(answers.clone(), query_counts.clone()).await;

        let rec_a = make_record("relay-a", "uid-a", "relay-a.example.com", "1.2.3.4");
        let rec_b = make_record("relay-b", "uid-b", "relay-b.example.com", "5.6.7.8");
        let live_records = Arc::new(StdMutex::new(Vec::<CloudflareDNSRecord>::new()));
        let live_records_api = live_records.clone();
        let list_done = Arc::new(tokio::sync::Notify::new());
        let list_done_api = list_done.clone();

        let (service, mut api_server) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let (dns_check_tx, dns_check_rx) = mpsc::channel(8);
        let ctx = Arc::new(Context {
            client: kube::Client::new(service, "default"),
            cloudflare_api: CloudflareApi::new(String::new()),
            do_dns_check: true,
            dns_check_tx: dns_check_tx.clone(),
            dns_lookup_success: Default::default(),
            reconcile_lock: Default::default(),
        });

        let rec_a_api = rec_a.clone();
        let rec_b_api = rec_b.clone();
        let mock_api = tokio::spawn(async move {
            while let Some((request, respond)) = api_server.next_request().await {
                let body = match (request.method(), request.uri().path()) {
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/cloudflarednsrecords") => {
                        let items = live_records_api.lock().unwrap().clone();
                        list_done_api.notify_one();
                        json!({
                            "apiVersion": "dns.cloudflare.com/v1alpha1",
                            "kind": "CloudflareDNSRecordList",
                            "metadata": {},
                            "items": items
                        })
                        .to_string()
                    }
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/relay-a") => {
                        serde_json::to_string(&rec_a_api).unwrap()
                    }
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/relay-b") => {
                        serde_json::to_string(&rec_b_api).unwrap()
                    }
                    (method, path) => panic!("unexpected request: {method} {path}"),
                };
                respond.send_response(
                    Response::builder()
                        .status(200)
                        .body(Body::from(body.into_bytes()))
                        .unwrap(),
                );
            }
        });

        let nameserver = Nameserver::Host {
            host: "localhost".to_string(),
            port: dns_addr.port(),
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            let stream = start_dns_check(
                ctx.clone(),
                dns_check_rx,
                Some(Duration::from_secs(3600)),
                nameserver,
                Duration::from_millis(30),
                Duration::from_millis(160),
            );
            futures::pin_mut!(stream);

            // Let the initial t=0 full-list tick complete while no records exist yet.
            tokio::select! {
                item = stream.next() => panic!("unexpected yield on empty list: {item:?}"),
                _ = list_done.notified() => {}
            }

            // Create relay-a and request its initial check while DNS returns NXDOMAIN.
            live_records.lock().unwrap().push(rec_a);
            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "relay-a".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();

            // Drive stream until relay-a has been queried at least twice (initial + fast retry),
            // then publish its A record and assert the fast retry yields it.
            let yielded = loop {
                tokio::select! {
                    item = stream.next() => break item.expect("stream ended unexpectedly"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let count = query_counts
                            .lock()
                            .unwrap()
                            .get("relay-a.example.com")
                            .copied()
                            .unwrap_or(0);
                        if count >= 2 {
                            answers
                                .lock()
                                .unwrap()
                                .insert("relay-a.example.com".to_string(), [1, 2, 3, 4]);
                        }
                    }
                }
            };
            assert_eq!(yielded.name, "relay-a");
            assert_eq!(ctx.dns_lookup_success.lock().await.get("uid-a"), Some(&true));
            let relay_a_count_after_match = query_counts
                .lock()
                .unwrap()
                .get("relay-a.example.com")
                .copied()
                .unwrap_or(0);

            // Now create relay-b, which never resolves. Drive stream well past the 160ms retry cap
            // and verify retries stop once the cap expires, and that relay-a is no longer retried.
            live_records.lock().unwrap().push(rec_b);
            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "relay-b".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();

            tokio::select! {
                item = stream.next() => panic!("unexpected yield for unresolved relay-b: {item:?}"),
                _ = tokio::time::sleep(Duration::from_millis(400)) => {}
            }
            let count_after_cap = query_counts
                .lock()
                .unwrap()
                .get("relay-b.example.com")
                .copied()
                .unwrap_or(0);
            assert!(
                count_after_cap >= 2,
                "expected at least one fast retry for relay-b before cap, got {count_after_cap}"
            );

            // Wait another ~120ms (4x retry interval) and confirm no further queries were sent.
            tokio::select! {
                item = stream.next() => panic!("unexpected yield after cap: {item:?}"),
                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
            }
            let count_later = query_counts
                .lock()
                .unwrap()
                .get("relay-b.example.com")
                .copied()
                .unwrap_or(0);
            assert_eq!(
                count_later, count_after_cap,
                "pending retries must stop once the retry cap expires"
            );
            let relay_a_count_later = query_counts
                .lock()
                .unwrap()
                .get("relay-a.example.com")
                .copied()
                .unwrap_or(0);
            assert_eq!(
                relay_a_count_later, relay_a_count_after_match,
                "matched record must be removed from pending retries"
            );
        })
        .await
        .expect("pending retry test timed out");

        dns_server.abort();
        drop(dns_check_tx);
        drop(ctx);
        mock_api.await.unwrap();
    }

    #[tokio::test]
    async fn pending_retry_skips_expired_entry_in_slow_batch() {
        let answers = Arc::new(StdMutex::new(HashMap::new()));
        let query_counts = Arc::new(StdMutex::new(HashMap::new()));
        let (dns_addr, dns_server) = spawn_toggleable_dns_server(answers, query_counts.clone()).await;

        let (mock_service, mut handle) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let client = kube::Client::new(mock_service, "app");
        let (dns_check_tx, dns_check_rx) = mpsc::channel(16);
        let ctx = Arc::new(Context {
            client,
            cloudflare_api: CloudflareApi::new("dummy".to_string()),
            do_dns_check: true,
            dns_check_tx: dns_check_tx.clone(),
            dns_lookup_success: Default::default(),
            reconcile_lock: Default::default(),
        });

        let rec_a = make_record("slow-a", "uid-sa", "slow-a.example.com", "1.2.3.4");
        let rec_b = make_record("slow-b", "uid-sb", "slow-b.example.com", "5.6.7.8");
        let rec_a_api = rec_a.clone();
        let rec_b_api = rec_b.clone();
        let list_done = Arc::new(tokio::sync::Notify::new());
        let list_done_api = list_done.clone();
        let get_counts = Arc::new(StdMutex::new(HashMap::<String, usize>::new()));
        let get_counts_api = get_counts.clone();

        let mock_api = tokio::spawn(async move {
            while let Some((req, respond)) = handle.next_request().await {
                let body = match (req.method(), req.uri().path()) {
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/cloudflarednsrecords") => {
                        list_done_api.notify_one();
                        json!({
                            "apiVersion": "dns.cloudflare.com/v1alpha1",
                            "kind": "CloudflareDNSRecordList",
                            "metadata": {},
                            "items": []
                        })
                        .to_string()
                    }
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/slow-a") => {
                        let n = {
                            let mut counts = get_counts_api.lock().unwrap();
                            let entry = counts.entry("slow-a".to_string()).or_insert(0);
                            *entry += 1;
                            *entry
                        };
                        if n >= 2 {
                            tokio::time::sleep(Duration::from_millis(140)).await;
                        }
                        serde_json::to_string(&rec_a_api).unwrap()
                    }
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/slow-b") => {
                        *get_counts_api.lock().unwrap().entry("slow-b".to_string()).or_insert(0) += 1;
                        serde_json::to_string(&rec_b_api).unwrap()
                    }
                    (method, path) => panic!("unexpected request: {method} {path}"),
                };
                respond.send_response(
                    Response::builder()
                        .status(200)
                        .body(Body::from(body.into_bytes()))
                        .unwrap(),
                );
            }
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            let stream = start_dns_check(
                ctx.clone(),
                dns_check_rx,
                Some(Duration::from_secs(3600)),
                Nameserver::Addr(dns_addr),
                Duration::from_millis(30),
                Duration::from_millis(90),
            );
            futures::pin_mut!(stream);

            tokio::select! {
                item = stream.next() => panic!("unexpected yield on empty list: {item:?}"),
                _ = list_done.notified() => {}
            }

            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "slow-a".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();
            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "slow-b".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();

            tokio::select! {
                item = stream.next() => panic!("unexpected yield for unresolved records: {item:?}"),
                _ = tokio::time::sleep(Duration::from_millis(280)) => {}
            }

            // slow-a's retry GET took 140ms, pushing both records past their 90ms deadline.
            // Neither slow-b's retry GET nor slow-a's retry DNS lookup should start after expiry.
            assert_eq!(get_counts.lock().unwrap().get("slow-a").copied(), Some(2));
            assert_eq!(get_counts.lock().unwrap().get("slow-b").copied(), Some(1));
            assert_eq!(query_counts.lock().unwrap().get("slow-a.example.com").copied(), Some(1));
            assert_eq!(query_counts.lock().unwrap().get("slow-b.example.com").copied(), Some(1));
        })
        .await
        .expect("slow batch retry test timed out");

        dns_server.abort();
        drop(dns_check_tx);
        drop(ctx);
        mock_api.await.unwrap();
    }

    /// Mock UDP DNS server supporting exact records and RFC 4592 single-parent wildcards (`*.<base>`).
    /// Exact records at a name shadow a wildcard for the same parent, regardless of qtype.
    async fn spawn_wildcard_dns_server(
        records: Arc<StdMutex<HashMap<(String, u16), MockAnswer>>>,
        queries: Arc<StdMutex<Vec<(String, u16)>>>,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        spawn_mock_dns_server(move |qname, qtype| {
            queries.lock().unwrap().push((qname.to_string(), qtype));
            let map = records.lock().unwrap();
            let has_exact_owner = map.keys().any(|(owner, _)| owner == qname);
            if has_exact_owner {
                map.get(&(qname.to_string(), qtype)).cloned()
            } else if let Some((_, parent)) = qname.split_once('.') {
                map.get(&(format!("*.{parent}"), qtype)).cloned()
            } else {
                None
            }
        })
        .await
    }

    #[tokio::test]
    async fn wildcard_dns_check_probes_distinct_names_and_supports_all_record_types() {
        use crate::resources::RecordType;

        let records = Arc::new(StdMutex::new(HashMap::<(String, u16), MockAnswer>::new()));
        let queries = Arc::new(StdMutex::new(Vec::<(String, u16)>::new()));
        // A specific relay record under the wildcard returns a different IP and shadows the wildcard for that name.
        records.lock().unwrap().insert(
            ("1234abcd-wxyz.af-south.relay.hyper.video".to_string(), 1),
            MockAnswer::A([10, 0, 0, 1]),
        );
        records
            .lock()
            .unwrap()
            .insert(("exact.example.com".to_string(), 1), MockAnswer::A([9, 9, 9, 9]));

        let (dns_addr, dns_server) = spawn_wildcard_dns_server(records.clone(), queries.clone()).await;

        let wildcard_rec = make_record(
            "prod-relays-http-wildcard",
            "uid-wildcard",
            "*.af-south.relay.hyper.video",
            "139.84.239.243",
        );
        let exact_rec = make_record("exact-rec", "uid-exact", "exact.example.com", "9.9.9.9");
        let list_done = Arc::new(tokio::sync::Notify::new());
        let list_done_api = list_done.clone();

        let (service, mut api_server) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        let (dns_check_tx, dns_check_rx) = mpsc::channel(8);
        let ctx = Arc::new(Context {
            client: kube::Client::new(service, "default"),
            cloudflare_api: CloudflareApi::new(String::new()),
            do_dns_check: true,
            dns_check_tx: dns_check_tx.clone(),
            dns_lookup_success: Default::default(),
            reconcile_lock: Default::default(),
        });

        let wildcard_api = wildcard_rec.clone();
        let exact_api = exact_rec.clone();
        let mock_api = tokio::spawn(async move {
            while let Some((request, respond)) = api_server.next_request().await {
                let body = match (request.method(), request.uri().path()) {
                    (&Method::GET, "/apis/dns.cloudflare.com/v1alpha1/cloudflarednsrecords") => {
                        list_done_api.notify_one();
                        json!({
                            "apiVersion": "dns.cloudflare.com/v1alpha1",
                            "kind": "CloudflareDNSRecordList",
                            "metadata": {},
                            "items": []
                        })
                        .to_string()
                    }
                    (
                        &Method::GET,
                        "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/prod-relays-http-wildcard",
                    ) => serde_json::to_string(&wildcard_api).unwrap(),
                    (
                        &Method::GET,
                        "/apis/dns.cloudflare.com/v1alpha1/namespaces/app/cloudflarednsrecords/exact-rec",
                    ) => serde_json::to_string(&exact_api).unwrap(),
                    (method, path) => panic!("unexpected request: {method} {path}"),
                };
                respond.send_response(
                    Response::builder()
                        .status(200)
                        .body(Body::from(body.into_bytes()))
                        .unwrap(),
                );
            }
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            let stream = start_dns_check(
                ctx.clone(),
                dns_check_rx,
                Some(Duration::from_secs(3600)),
                Nameserver::Addr(dns_addr),
                Duration::from_millis(30),
                Duration::from_secs(2),
            );
            futures::pin_mut!(stream);

            tokio::select! {
                item = stream.next() => panic!("unexpected yield on empty list: {item:?}"),
                _ = list_done.notified() => {}
            }

            // Trigger wildcard check before the wildcard exists in DNS.
            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "prod-relays-http-wildcard".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();

            // Wait for at least two NXDOMAIN probe attempts, then publish the wildcard answer.
            let yielded = loop {
                tokio::select! {
                    item = stream.next() => break item.expect("stream ended unexpectedly"),
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let wildcard_probes: Vec<String> = queries
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(q, qtype)| *qtype == 1 && q.ends_with(".af-south.relay.hyper.video"))
                            .map(|(q, _)| q.clone())
                            .collect();
                        if wildcard_probes.len() >= 2 {
                            records.lock().unwrap().insert(
                                ("*.af-south.relay.hyper.video".to_string(), 1),
                                MockAnswer::A([139, 84, 239, 243]),
                            );
                        }
                    }
                }
            };
            assert_eq!(yielded.name, "prod-relays-http-wildcard");
            assert_eq!(ctx.dns_lookup_success.lock().await.get("uid-wildcard"), Some(&true));

            let wildcard_probes: Vec<String> = queries
                .lock()
                .unwrap()
                .iter()
                .filter(|(q, qtype)| *qtype == 1 && q.ends_with(".af-south.relay.hyper.video"))
                .map(|(q, _)| q.clone())
                .collect();
            assert!(
                wildcard_probes.len() >= 3,
                "expected at least 3 probe queries (2 misses + 1 hit), got {wildcard_probes:?}"
            );
            let unique_probes: HashSet<&str> = wildcard_probes.iter().map(String::as_str).collect();
            assert_eq!(
                unique_probes.len(),
                wildcard_probes.len(),
                "each wildcard check should use a fresh probe label: {wildcard_probes:?}"
            );
            for probe in &wildcard_probes {
                let label = probe
                    .strip_suffix(".af-south.relay.hyper.video")
                    .expect("probe must be under wildcard parent");
                assert!(!label.contains('.'), "probe must be a direct child label: {probe}");
                assert!(
                    label.starts_with("cf-dns-check-"),
                    "probe label must use distinct prefix: {probe}"
                );
                assert_ne!(probe, "1234abcd-wxyz.af-south.relay.hyper.video");
            }

            // A non-wildcard record must still be queried verbatim.
            dns_check_tx
                .send(DnsCheckRequest::CheckSingleRecord {
                    name: "exact-rec".to_string(),
                    namespace: "app".to_string(),
                })
                .await
                .unwrap();
            let exact_yielded = stream.next().await.expect("expected exact record yield");
            assert_eq!(exact_yielded.name, "exact-rec");
            assert!(queries
                .lock()
                .unwrap()
                .iter()
                .any(|(q, qtype)| q == "exact.example.com" && *qtype == 1));
        })
        .await
        .expect("wildcard dns check test timed out");

        // Verify wildcard resolution works for every record type supported by dns::lookup::resolve.
        {
            let mut map = records.lock().unwrap();
            map.insert(
                ("*.types.example.com".to_string(), 1),
                MockAnswer::A([139, 84, 239, 243]),
            );
            map.insert(
                ("*.types.example.com".to_string(), 28),
                MockAnswer::Aaaa("2001:db8::1".parse::<std::net::Ipv6Addr>().unwrap().octets()),
            );
            map.insert(
                ("*.types.example.com".to_string(), 5),
                MockAnswer::Cname("target.example.com".to_string()),
            );
            map.insert(
                ("*.types.example.com".to_string(), 15),
                MockAnswer::Mx(10, "mail.example.com".to_string()),
            );
            map.insert(
                ("*.types.example.com".to_string(), 16),
                MockAnswer::Txt("v=spf1 -all".to_string()),
            );
            map.insert(
                ("*.types.example.com".to_string(), 2),
                MockAnswer::Ns("ns1.example.com".to_string()),
            );
        }

        let cases = [
            (RecordType::A, "139.84.239.243"),
            (RecordType::AAAA, "2001:db8::1"),
            (RecordType::CNAME, "target.example.com."),
            (RecordType::MX, "10 mail.example.com."),
            (RecordType::TXT, "v=spf1 -all"),
            (RecordType::NS, "ns1.example.com."),
        ];
        for (ty, expected) in cases {
            let resolved = dns_lookup::resolve("*.types.example.com", ty, dns_addr)
                .await
                .unwrap_or_else(|err| panic!("wildcard resolve failed for {ty:?}: {err:?}"))
                .unwrap_or_else(|| panic!("expected supported record type {ty:?}"));
            assert_eq!(resolved, vec![expected.to_string()], "mismatch for {ty:?}");
        }

        // Trailing dot and surrounding whitespace on a wildcard also resolve.
        let resolved_fqdn = dns_lookup::resolve(" *.types.example.com. ", RecordType::A, dns_addr)
            .await
            .expect("trailing-dot wildcard should resolve")
            .expect("A is supported");
        assert_eq!(resolved_fqdn, vec!["139.84.239.243".to_string()]);

        // Wildcards near the 253-byte DNS name limit shrink the probe label so valid names still resolve.
        let make_suffix = |len: usize| {
            let mut labels = Vec::new();
            let mut remaining = len;
            while remaining > 63 {
                labels.push("a".repeat(63));
                remaining -= 64;
            }
            labels.push("b".repeat(remaining));
            let s = labels.join(".");
            assert_eq!(s.len(), len);
            s
        };
        for (suffix_len, expect_prefix, expected_label_len) in [(229, true, 23), (230, false, 10), (251, false, 1)] {
            let suffix = make_suffix(suffix_len);
            let wildcard = format!("*.{suffix}");
            records
                .lock()
                .unwrap()
                .insert((wildcard.clone(), 1), MockAnswer::A([139, 84, 239, 243]));
            let resolved = dns_lookup::resolve(&wildcard, RecordType::A, dns_addr)
                .await
                .unwrap_or_else(|err| panic!("wildcard resolve failed for suffix len {suffix_len}: {err:?}"))
                .expect("A is supported");
            assert_eq!(resolved, vec!["139.84.239.243".to_string()]);
            let last_qname = queries.lock().unwrap().last().unwrap().0.clone();
            let label = last_qname
                .strip_suffix(&format!(".{suffix}"))
                .expect("probe must be under long wildcard suffix");
            assert_eq!(label.len(), expected_label_len);
            assert_eq!(label.starts_with("cf-dns-check-"), expect_prefix);
            assert!(last_qname.len() <= 253);
        }

        // Malformed or rsdns-unsupported wildcards are left unchanged and rejected locally without sending UDP queries.
        let overlong_wildcard = format!("*.{}", make_suffix(252));
        let queries_before = queries.lock().unwrap().len();
        for invalid in [
            "*",
            "*.",
            "*..example.com",
            "*.*.types.example.com",
            "foo.*.types.example.com",
            "*foo.types.example.com",
            overlong_wildcard.as_str(),
        ] {
            assert!(
                dns_lookup::resolve(invalid, RecordType::A, dns_addr).await.is_err(),
                "expected invalid wildcard {invalid:?} to fail resolution"
            );
        }
        assert_eq!(
            queries.lock().unwrap().len(),
            queries_before,
            "invalid wildcards must fail client-side without sending UDP queries"
        );

        dns_server.abort();
        drop(dns_check_tx);
        drop(ctx);
        mock_api.await.unwrap();
    }
}
