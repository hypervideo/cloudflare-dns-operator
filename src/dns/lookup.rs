use crate::resources::RecordType;
use eyre::{
    bail,
    Result,
};
use rsdns::{
    clients::{
        tokio::Client,
        ClientConfig,
    },
    records::{
        data::{
            Aaaa,
            Cname,
            Mx,
            Ns,
            Txt,
            A,
        },
        Class,
    },
};
use std::{
    borrow::Cow,
    net::SocketAddr,
    time::Duration,
};
use tokio::time::sleep;

#[doc(hidden)]
#[allow(dead_code)]
pub async fn wait_for_dns_record(
    domain: &str,
    ip: std::net::Ipv4Addr,
    max_wait: Option<Duration>,
    step: Duration,
    nameserver: SocketAddr,
) -> Result<(), eyre::Error> {
    debug!("Waiting for DNS record to propagate...");
    let start = std::time::Instant::now();

    loop {
        if let Some(max_wait) = max_wait {
            if start.elapsed() > max_wait {
                // it can take a while...
                bail!("DNS record propagation timeout");
            }
        }

        if check_dns_record(domain, ip, nameserver).await? {
            info!("DNS record for {domain:?} propagated successfully");
            break;
        }

        warn!("DNS record not propagated yet. Waiting...");
        sleep(step).await;
    }

    Ok(())
}

#[doc(hidden)]
pub async fn check_dns_record(
    domain: &str,
    ip: std::net::Ipv4Addr,
    nameserver: SocketAddr,
) -> Result<bool, eyre::Error> {
    debug!(?domain, ?ip, "Checking DNS record...");
    match get_a_records(domain, nameserver).await {
        Ok(ips) => Ok(ips.contains(&(A { address: ip }))),
        Err(e) => {
            warn!("Failed to resolve DNS record: {e}");
            sleep(Duration::from_secs(1)).await;
            Ok(false)
        }
    }
}

const WILDCARD_PROBE_PREFIX: &str = "cf-dns-check-";

/// Returns the domain name to query for `record_name`.
///
/// For a wildcard (`*.example.com`), replaces the leading `*` label with a fresh random probe label
/// (`cf-dns-check-<random>.example.com`) so each check tests the wildcard without hitting specific records or reusing a
/// negatively cached probe name. Non-wildcard names are returned unchanged.
fn query_name(record_name: &str) -> Cow<'_, str> {
    let trimmed = record_name.trim();
    let Some(suffix) = trimmed.strip_prefix("*.") else {
        return Cow::Borrowed(record_name);
    };
    if suffix.starts_with('.') || suffix.trim_end_matches('.').is_empty() || suffix.contains('*') {
        return Cow::Borrowed(record_name);
    }
    Cow::Owned(format!("{WILDCARD_PROBE_PREFIX}{}.{suffix}", super::util::id()))
}

async fn get_a_records(qname: &str, nameserver: SocketAddr) -> Result<Vec<A>> {
    let probe = query_name(qname);
    let config = ClientConfig::with_nameserver(nameserver);
    let mut client = Client::new(config).await?;
    let rrset = client.query_rrset::<A>(&probe, Class::IN).await?;
    Ok(rrset.rdata)
}

/// Resolve a DNS record using the specified nameserver. Will stringify the result according to [RFC 1035](https://datatracker.ietf.org/doc/html/rfc1035).
pub async fn resolve(qname: &str, ty: RecordType, nameserver: SocketAddr) -> rsdns::Result<Option<Vec<String>>> {
    let probe = query_name(qname);
    debug!(record_name = qname, qname = %probe, ?ty, "DNS record lookup...");

    let config = ClientConfig::with_nameserver(nameserver);
    let mut client = Client::new(config).await?;

    let result = match ty {
        RecordType::A => {
            let result = client.query_rrset::<A>(&probe, Class::IN).await?;
            result.rdata.iter().map(|a| a.address.to_string()).collect()
        }
        RecordType::AAAA => {
            let result = client.query_rrset::<Aaaa>(&probe, Class::IN).await?;
            result.rdata.iter().map(|a| a.address.to_string()).collect()
        }
        RecordType::CNAME => {
            let result = client.query_rrset::<Cname>(&probe, Class::IN).await?;
            result.rdata.iter().map(|cname| cname.cname.to_string()).collect()
        }

        RecordType::MX => {
            let result = client.query_rrset::<Mx>(&probe, Class::IN).await?;
            result
                .rdata
                .iter()
                .map(|mx| format!("{} {}", mx.preference, mx.exchange))
                .collect()
        }

        RecordType::TXT => {
            let result = client.query_rrset::<Txt>(&probe, Class::IN).await?;
            result
                .rdata
                .iter()
                .map(|mx| String::from_utf8_lossy(&mx.text).to_string())
                .collect()
        }

        RecordType::NS => {
            let result = client.query_rrset::<Ns>(&probe, Class::IN).await?;
            result.rdata.iter().map(|mx| mx.nsdname.to_string()).collect()
        }

        ty => {
            error!(?ty, "Cannot resolve this record type");
            return Ok(None);
        }
    };

    Ok(Some(result))
}
